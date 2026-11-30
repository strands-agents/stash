use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::file;
use crate::post::{Export, Poster};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use prost::Message;

/// A place that receives each snapshot of a mount.
#[derive(Clone, Debug)]
pub enum Destination {
    /// One JSON line for each snapshot, appended to this file.
    File(PathBuf),
    /// The snapshot as protobuf, posted to a collector.
    Otlp(Export),
}

/// Whether the last send of a sink failed. A log line goes out when the state
/// changes, so a collector that stays down logs once, not for each send.
#[derive(Debug, Default)]
pub(crate) struct Failing(AtomicBool);

impl Failing {
    pub(crate) fn note(&self, name: impl std::fmt::Display, sent: &Result<(), String>) {
        match sent {
            Ok(()) => {
                if self.0.swap(false, Ordering::Relaxed) {
                    tracing::info!("{name} works again");
                }
            }
            Err(why) => {
                if !self.0.swap(true, Ordering::Relaxed) {
                    tracing::warn!("{name} fails: {why}");
                }
            }
        }
    }
}

/// A destination that is open, and whether its last send failed.
struct Output {
    open: Open,
    failing: Failing,
}

enum Open {
    File(PathBuf, Mutex<FileOutput>),
    Otlp(Poster),
}

struct FileOutput {
    handle: Option<file::MetricsFile>,
    opened_once: bool,
    generation: Result<FileGeneration, String>,
}

#[derive(Debug)]
struct FileGeneration {
    root: PathBuf,
    handle: File,
    device: u64,
    inode: u64,
}

impl FileGeneration {
    fn capture(path: &Path) -> Result<Self, String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("the metrics path {} has no parent", path.display()))?;
        let root = match fs::symlink_metadata(parent) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => parent,
            Ok(_) | Err(_) => parent.parent().ok_or_else(|| {
                format!("the metrics path {} has no mount directory", path.display())
            })?,
        };
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)
            .map_err(|error| error.to_string())?;
        let metadata = handle.metadata().map_err(|error| error.to_string())?;
        Ok(FileGeneration {
            root: root.to_path_buf(),
            handle,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn verify(&self) -> Result<(), String> {
        let open = self.handle.metadata().map_err(|error| error.to_string())?;
        let metadata = fs::symlink_metadata(&self.root).map_err(|error| error.to_string())?;
        if metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && open.dev() == self.device
            && open.ino() == self.inode
            && metadata.dev() == open.dev()
            && metadata.ino() == open.ino()
        {
            return Ok(());
        }
        Err(format!(
            "the mount generation at {} has changed",
            self.root.display()
        ))
    }
}

impl FileOutput {
    fn new(path: &Path) -> Self {
        FileOutput {
            handle: None,
            opened_once: false,
            generation: FileGeneration::capture(path),
        }
    }
}

impl Output {
    fn new(open: Open) -> Self {
        Output {
            open,
            failing: Failing::default(),
        }
    }

    /// The open form of `destination`. A file is opened on its first snapshot,
    /// so filesystem output never delays recorder startup.
    fn start(destination: &Destination) -> Option<Self> {
        match destination {
            Destination::File(path) => Some(Output::new(Open::File(
                path.clone(),
                Mutex::new(FileOutput::new(path)),
            ))),
            Destination::Otlp(export) => match Poster::new(export) {
                Ok(poster) => Some(Output::new(Open::Otlp(poster))),
                Err(why) => {
                    tracing::warn!("the metrics are not exported: {why}");
                    None
                }
            },
        }
    }

    /// Send `request`. A failure is logged and goes no further, so a full or
    /// read-only folder never stops a mount or the agent.
    fn send(&self, request: &ExportMetricsServiceRequest) {
        let (name, sent) = match &self.open {
            Open::File(path, handle) => {
                let name = format!("the metrics file {}", path.display());
                let sent = one_line(request).and_then(|line| {
                    let mut output = handle
                        .lock()
                        .map_err(|_| "the metrics output lock is poisoned".to_string())?;
                    if output.handle.is_none() {
                        output.generation.as_ref().map_err(Clone::clone)?.verify()?;
                        let opened = if output.opened_once {
                            file::open(path)
                        } else {
                            file::open_with_parent(path)
                        }
                        .map_err(|error| error.to_string())?;
                        output.generation.as_ref().map_err(Clone::clone)?.verify()?;
                        output.handle = Some(opened);
                        output.opened_once = true;
                    }
                    let sent = file::append(
                        output
                            .handle
                            .as_ref()
                            .ok_or_else(|| "the metrics file is not open".to_string())?,
                        &line,
                    )
                    .map_err(|error| error.to_string());
                    if sent.is_err() {
                        output.handle = None;
                    }
                    sent
                });
                (name, sent)
            }
            Open::Otlp(poster) => (
                format!("the metrics export to {}", poster.host()),
                poster.post(request.encode_to_vec()),
            ),
        };
        self.failing.note(name, &sent);
    }
}

/// One OTLP request becomes one JSON line in a file and one protobuf message
/// for a collector, in the order of the destinations. Both come from the one
/// value that `opentelemetry-proto` makes from the snapshot of the SDK, and a
/// failure of one destination never skips another.
pub(crate) struct Exporter {
    outputs: Vec<Output>,
}

impl Exporter {
    /// The exporter for `destinations`, or `None` when none can start. Each
    /// destination that cannot start is logged, and the others still work.
    pub(crate) fn open(destinations: &[Destination]) -> Option<Self> {
        let outputs: Vec<Output> = destinations.iter().filter_map(Output::start).collect();
        (!outputs.is_empty()).then_some(Exporter { outputs })
    }

    /// An exporter that sends each snapshot nowhere.
    pub(crate) fn none() -> Self {
        Exporter {
            outputs: Vec::new(),
        }
    }
}

impl std::fmt::Debug for Exporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exporter")
            .field("destinations", &self.outputs.len())
            .finish()
    }
}

fn one_line(request: &ExportMetricsServiceRequest) -> Result<Vec<u8>, String> {
    let mut line = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    line.push(b'\n');
    Ok(line)
}

impl PushMetricExporter for Exporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let request = ExportMetricsServiceRequest::from(metrics);
        for output in &self.outputs {
            output.send(&request);
        }
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> Result<(), OTelSdkError> {
        Ok(())
    }

    /// Each line holds what changed since the one before. An idle interval
    /// makes no snapshot, so nothing is written or sent.
    fn temporality(&self) -> Temporality {
        Temporality::Delta
    }
}

#[cfg(test)]
mod tests;
