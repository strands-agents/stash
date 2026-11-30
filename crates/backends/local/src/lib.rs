#![forbid(unsafe_code)]

//! The local store of each mount, as a [`Source`]. Each note is one file below
//! `memories/` in the folder of the store, which is `local/` in the mount
//! point. [`note`] has the format and the checks of a note.

pub mod note;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use stash_backend::{
    BackendDirPath, BackendError, CapabilitySet, HydrationPlan, Result, SharedClients, Source,
};

use crate::note::{MEMORIES, SCRATCHPAD};

/// The config of the local store. It has no key: each mount has the store.
#[derive(
    Clone, Debug, Default, PartialEq, Serialize, Deserialize, stash_backend::__schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "stash_backend::__schemars")]
pub struct LocalConfig {
    /// The folder of the store. The daemon sets it to `local/` in the mount
    /// point, so each note file is the note.
    #[serde(skip)]
    #[schemars(skip)]
    pub dir: Option<PathBuf>,
    /// The file of the ID of the store ([`note::store_id`]). The daemon sets
    /// it in its data root, where the agent does not see it.
    #[serde(skip)]
    #[schemars(skip)]
    pub id_file: Option<PathBuf>,
    /// Whether the mount takes notes (`[extraction]`). Without it, the store
    /// has no `memories/` folder.
    #[serde(skip)]
    #[schemars(skip)]
    pub extraction: bool,
}

pub struct LocalStore {
    id: String,
    extraction: bool,
    /// The name of each note file when the store started ([`note::names`]).
    names: Vec<String>,
}

impl Source for LocalStore {
    type Config = LocalConfig;
    // shortcut: no search, because the agent greps the notes; add search when
    // a mount holds more notes than a grep reads quickly.
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new();

    async fn init(config: LocalConfig, _clients: &SharedClients) -> Result<Self> {
        let (Some(dir), Some(id_file)) = (&config.dir, &config.id_file) else {
            return Err(BackendError::validation().with_code("the local store has no dir"));
        };
        let failed = |path: &std::path::Path, error: std::io::Error| {
            BackendError::other().with_code(format!("{}: {error}", path.display()))
        };
        let id = note::store_id(id_file).map_err(|error| failed(id_file, error))?;
        let names = note::names(dir).map_err(|error| failed(dir, error))?;
        Ok(LocalStore {
            id,
            extraction: config.extraction,
            names,
        })
    }

    fn source_description(&self) -> Option<String> {
        let context = stash_prompts::context! {
            memories => MEMORIES,
            scratchpad => SCRATCHPAD,
            extraction => self.extraction,
        };
        stash_prompts::render(stash_prompts::LOCAL_SOURCE, context)
            .inspect_err(|error| tracing::error!("the local source lines did not render: {error}"))
            .ok()
    }

    fn hydration_plan(&self) -> HydrationPlan {
        let folders = [MEMORIES, SCRATCHPAD]
            .into_iter()
            .filter(|folder| self.extraction || *folder != MEMORIES)
            .filter_map(|folder| BackendDirPath::parse(folder).ok())
            .collect();
        HydrationPlan::default().with_directories(folders)
    }
}

impl LocalStore {
    /// The ID of the store, which the key of each copy of its notes holds.
    pub fn store_id(&self) -> &str {
        &self.id
    }

    /// The name of each note file when the store started.
    pub fn names(&self) -> &[String] {
        &self.names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_backend::{AnySource, Capability, Intervals, Mounted};

    /// The local store at `root/local`, with `extraction`.
    fn config(root: &std::path::Path, extraction: bool) -> LocalConfig {
        LocalConfig {
            dir: Some(root.join("local")),
            id_file: Some(root.join("store-id")),
            extraction,
        }
    }

    #[tokio::test]
    async fn the_store_starts_with_its_id_and_its_notes_and_shows_the_notes_folder_only_with_extraction()
     {
        let root = std::env::temp_dir().join(format!("stash-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("local")).unwrap();
        let saved = note::entry("Build steps", "## Key facts\n- make lint").unwrap();
        note::save(&root.join("local"), &saved).unwrap();

        let clients = SharedClients::default();
        let start = |extraction| LocalStore::init(config(&root, extraction), &clients);
        let (with, without) = (start(true).await.unwrap(), start(false).await.unwrap());
        let (id, names) = (with.store_id().to_string(), with.names().to_vec());
        let folders = |store: LocalStore| -> Vec<String> {
            let source = Mounted::new(store, Intervals::default(), &[]);
            for capability in [
                Capability::List,
                Capability::Get,
                Capability::Search,
                Capability::Ingest,
            ] {
                assert!(!source.can(capability), "{capability}");
            }
            (source.hydration_plan().directories.iter())
                .map(ToString::to_string)
                .collect()
        };

        let written = std::fs::read_to_string(root.join("store-id"));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            written.unwrap(),
            id,
            "the ID is in the file that the daemon names"
        );
        assert_eq!(names, ["build-steps"]);
        assert_eq!(folders(with), ["memories", "scratchpad"]);
        assert_eq!(folders(without), ["scratchpad"]);
    }

    #[test]
    fn the_source_page_names_the_scratchpad_and_the_notes_only_with_extraction() {
        let lines = |extraction| {
            let store = LocalStore {
                id: String::new(),
                extraction,
                names: Vec::new(),
            };
            store.source_description().unwrap()
        };
        let scratchpad =
            "Scratchpad: /local/scratchpad/, the one folder of the mount that you write.\n";

        let with = lines(true);
        assert!(
            with.starts_with(
                "Notes from this and earlier sessions, written by the agent in each session as it \
                 works. Each note covers one topic: "
            ),
            "{with}"
        );
        assert!(with.contains("\nNotes: /local/memories/, "), "{with}");
        assert!(with.ends_with(scratchpad), "{with}");
        assert_eq!(lines(false), scratchpad);
    }

    #[tokio::test]
    async fn a_store_with_no_folder_does_not_start() {
        let started = LocalStore::init(LocalConfig::default(), &SharedClients::default()).await;

        assert!(started.is_err());
    }
}
