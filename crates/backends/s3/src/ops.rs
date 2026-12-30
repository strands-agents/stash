//! The calls of the S3 API that the source makes, through the AWS SDK. Each
//! key goes through [`S3Ops::path_of`], so the source reads no key outside its
//! prefix, and no key becomes a path outside the source's folder.

use std::time::{Duration, SystemTime};

use aws_config::SdkConfig;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_smithy_runtime_api::client::result::SdkError;
use aws_smithy_runtime_api::http::Response;
use aws_smithy_types::error::display::DisplayErrorContext;
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use aws_smithy_types::timeout::TimeoutConfig;
use stash_backend::{
    BackendError, BackendErrorKind, BackendFilePath, Cursor, Result, RetryPolicy, Timestamp,
    UNSENT, observed_request_with,
};

use crate::listing::{Listed as ListedObject, Listing};
use crate::object::S3Object;

/// The time limit of each call to S3: a listing, or a get with its download.
/// Both share it, so it fits the slower one: the download of a 10 MiB object,
/// the largest by default.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The most keys that S3 gives in one page of a listing.
const MAX_PAGE_KEYS: usize = 1000;

/// The most keys of one page of `list_objects`, so the page prints whole.
const LISTING_PAGE_KEYS: i32 = 100;

pub(crate) const LIST_OBJECTS: &str = "ListObjectsV2";
pub(crate) const GET_OBJECT: &str = "GetObject";
pub(crate) const PUT_OBJECT: &str = "PutObject";

/// The user metadata of the copy of a note: its `stash_key`, so the mount that
/// saved the note knows the copy, as a memory's record metadata does. S3 sends
/// it as the header `x-amz-meta-stash-key`.
pub(crate) const NOTE_KEY_METADATA: &str = "stash-key";

pub(crate) struct S3Ops {
    client: Client,
    bucket: String,
    /// The read prefix: empty, or text that ends with `/`.
    prefix: String,
    /// The prefix of each write, which the source shows no key below.
    hidden: Vec<String>,
    /// The largest object that a call downloads.
    limit: u64,
    /// The longest that a get takes, its download included.
    call_timeout: Duration,
}

/// One page of a listing, and the keys of it that the mount does not show.
pub(crate) struct Listed {
    pub(crate) objects: Vec<S3Object>,
    pub(crate) next: Option<Cursor>,
    pub(crate) skipped: Vec<Skipped>,
}

/// A key of a listing that the mount does not show, and why.
pub(crate) struct Skipped {
    pub(crate) key: String,
    pub(crate) why: Skip,
}

/// Why the mount does not show a key of a listing.
pub(crate) enum Skip {
    /// It is over `max_object_bytes`, so it is not downloaded: from the size
    /// that the listing gives, or from the `Content-Length` of its get when it
    /// grew after the listing. The error says its size.
    OverLimit(BackendError),
    /// It is not a path below the source's folder, such as `a//b`.
    NotAPath,
    /// Its get failed for a reason that a retry does not fix, such as access
    /// denied.
    Unreadable(BackendError),
}

impl S3Ops {
    pub(crate) fn new(
        sdk: &SdkConfig,
        bucket: &str,
        prefix: &str,
        limit: u64,
        endpoint: Option<&str>,
    ) -> Self {
        // `Mounted` retries a failed read, so the SDK does not.
        let mut config = aws_sdk_s3::config::Builder::from(sdk)
            .retry_config(RetryConfig::disabled())
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(CALL_TIMEOUT)
                    .build(),
            );
        if let Some(url) = endpoint {
            // An endpoint that is not the regional one, such as a VPC endpoint,
            // takes the bucket in the path.
            config = config.endpoint_url(url).force_path_style(true);
        }
        S3Ops {
            client: Client::from_conf(config.build()),
            bucket: bucket.to_string(),
            prefix: prefix.to_string(),
            hidden: Vec::new(),
            limit,
            call_timeout: CALL_TIMEOUT,
        }
    }

    /// The same calls, with `timeout` for each get, for a test that must not
    /// wait a whole minute.
    #[cfg(test)]
    pub(crate) fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// The path of `key` below the source's folder, which is the key without
    /// the prefix: `docs/runbooks/deploy.md` is `runbooks/deploy.md` with the
    /// prefix `docs/`. `None` for a key outside the prefix, a folder marker
    /// such as `runbooks/`, or a key that is not a path, such as `a//b` or
    /// `../x`.
    pub(crate) fn path_of(&self, key: &str) -> Option<BackendFilePath> {
        let path = key.strip_prefix(&self.prefix)?;
        if path.is_empty() || path.ends_with('/') || self.is_hidden(key) {
            return None;
        }
        BackendFilePath::parse(path).ok()
    }

    /// The same calls, which show no key below any of `prefixes`, the prefix
    /// of each write.
    pub(crate) fn with_hidden(mut self, prefixes: Vec<String>) -> Self {
        self.hidden = prefixes;
        self
    }

    /// `key` is below the prefix of a write: Stash wrote it, and the source
    /// does not show it.
    pub(crate) fn is_hidden(&self, key: &str) -> bool {
        (self.hidden.iter()).any(|prefix| key.starts_with(prefix.as_str()))
    }

    /// Lists one page of objects whose keys start with `folder`, a key prefix
    /// inside the source's prefix, and downloads each object that it can show.
    /// An object that cannot be read, such as one that the credentials may not
    /// get, is left out of the page, and the daemon log names it. The first
    /// page, with no `cursor`, fails with the first error when no object of it
    /// could be read, so credentials that may list but not get fail; a later
    /// page does not, so that it keeps the pages before it. A get that
    /// fails for a transient reason, such as `SlowDown`, is retried alone, with
    /// the retry policy of every call, so that a failure that one retry fixes
    /// downloads no other object again. If it still fails, the page fails, so
    /// that hydration names it and a later start fetches the folder again;
    /// `Mounted` also tries the page again, which downloads its other objects
    /// again. With `direct`,
    /// it lists only the objects in `folder` itself, not in a folder below it.
    /// `Lists::list` calls it, so it is what loads each `prefetch` folder in a
    /// hydration plan.
    pub(crate) async fn list(
        &self,
        folder: &str,
        direct: bool,
        cursor: Option<&Cursor>,
        max: Option<usize>,
    ) -> Result<Listed> {
        let mut request = (self.client.list_objects_v2())
            .bucket(&self.bucket)
            .prefix(folder);
        if direct {
            request = request.delimiter("/");
        }
        if let Some(max) = max {
            let keys = i32::try_from(max.min(MAX_PAGE_KEYS)).unwrap_or(1000);
            request = request.max_keys(keys);
        }
        if let Some(cursor) = cursor {
            request = request.continuation_token(cursor.as_str());
        }
        let page = Box::pin(sent(LIST_OBJECTS, request.send())).await?;
        let mut listed = Listed {
            objects: Vec::new(),
            next: page.next_continuation_token().map(Cursor::new),
            skipped: Vec::new(),
        };
        // shortcut: each object is fetched in turn; fetch a few at a time
        // when a prefetch of many small objects is too slow at start.
        for object in page.contents() {
            let Some(key) = object.key() else { continue };
            if key.ends_with('/') || self.is_hidden(key) {
                continue;
            }
            let size = object.size().and_then(|size| u64::try_from(size).ok());
            let why = match (self.path_of(key), size) {
                (None, _) => Skip::NotAPath,
                // An object over the limit is skipped from the size that the
                // listing gives, so it is never downloaded.
                (Some(_), Some(size)) if size > self.limit => {
                    Skip::OverLimit(too_large(key, size, self.limit))
                }
                (Some(_), _) => {
                    match RetryPolicy::default().run(|| Box::pin(self.get(key))).await {
                        Ok(object) => {
                            listed.objects.push(object);
                            continue;
                        }
                        Err(error) if error.is_transient() => return Err(error),
                        Err(error) if error.kind == BackendErrorKind::ResourceTooLarge => {
                            Skip::OverLimit(error)
                        }
                        Err(error) => Skip::Unreadable(error),
                    }
                }
            };
            listed.skipped.push(Skipped {
                key: key.to_string(),
                why,
            });
        }
        // A first page of which no object could be read is the error of its
        // first get, so that a source whose credentials may list but not get
        // fails its hydration and does not show an empty folder. A later page
        // is not: its failure would drop the pages that loaded before it.
        let first_error = (listed.skipped.iter()).find_map(|skipped| match &skipped.why {
            Skip::Unreadable(error) => Some(error.clone()),
            _ => None,
        });
        match first_error {
            Some(error) if listed.objects.is_empty() && cursor.is_none() => Err(error),
            _ => Ok(listed),
        }
    }

    /// One page of the folders and the objects in `folder`, a key prefix
    /// inside the source's prefix (the prefix itself for the top of the
    /// source), with no object downloaded. The page names each folder and
    /// object by its path below the source's folder, as the mount shows it.
    pub(crate) async fn list_page(&self, folder: &str, cursor: Option<&str>) -> Result<Listing> {
        if self.is_hidden(folder) {
            return Err(BackendError::validation().with_code(format!(
                "{folder} is a folder that Stash writes to, which this source does not show"
            )));
        }
        let mut request = (self.client.list_objects_v2())
            .bucket(&self.bucket)
            .prefix(folder)
            .delimiter("/")
            .max_keys(LISTING_PAGE_KEYS);
        let (number, token) = match cursor {
            Some(cursor) => Listing::cursor_of(cursor).ok_or_else(|| {
                BackendError::validation().with_code(format!(
                    "the cursor {cursor:?} is not `<page>:<token>`, as a page names its next page"
                ))
            })?,
            None => (1, ""),
        };
        let below = |key: &str| key.strip_prefix(&self.prefix).map(str::to_string);
        let relative = below(folder).unwrap_or_default();
        let path = Listing::path_of(&relative, number)?;
        if !token.is_empty() {
            request = request.continuation_token(token);
        }
        let page = Box::pin(sent(LIST_OBJECTS, request.send())).await?;
        let folders = (page.common_prefixes().iter())
            .filter_map(|common| common.prefix())
            .filter(|folder| !self.is_hidden(folder))
            .filter_map(below)
            // A folder with no local path, such as `a//` or one with a name
            // over 255 bytes, is no folder to list.
            .filter(|folder| Listing::path_of(folder, 1).is_ok())
            .collect();
        let objects = (page.contents().iter())
            .filter_map(|object| {
                let path = self.path_of(object.key()?)?;
                let size = object.size().and_then(|size| u64::try_from(size).ok())?;
                Some(ListedObject {
                    path: path.to_string(),
                    size,
                    modified: object.last_modified().and_then(timestamp),
                    over_limit: size > self.limit,
                })
            })
            .collect();
        Ok(Listing {
            id: format!("{folder}#{number}"),
            folder: relative,
            folders,
            objects,
            page: number,
            next: (page.next_continuation_token())
                .map(|token| format!("{}:{token}", number.saturating_add(1))),
            path,
        })
    }

    /// The object `key`, with its bytes. A key that the source does not show
    /// is `NotFound`; an object over the limit is `ResourceTooLarge`, and its
    /// body is not read. A get that takes longer than the call timeout, its
    /// download included, is `Timeout`.
    pub(crate) async fn get(&self, key: &str) -> Result<S3Object> {
        let path = self.path_of(key).ok_or_else(|| {
            BackendError::not_found().with_code(format!("{key} is not an object of this source"))
        })?;
        tokio::time::timeout(self.call_timeout, Box::pin(self.download(key, path)))
            .await
            .map_err(|_| {
                BackendError::timeout().with_code(format!(
                    "{GET_OBJECT} {key}: no whole object in {:?}",
                    self.call_timeout
                ))
            })?
    }

    /// One GetObject of `key`, and the read of its body.
    async fn download(&self, key: &str, path: BackendFilePath) -> Result<S3Object> {
        let request = self.client.get_object().bucket(&self.bucket).key(key);
        let output = Box::pin(sent(GET_OBJECT, request.send())).await?;
        let size = output
            .content_length()
            .and_then(|size| u64::try_from(size).ok())
            .unwrap_or_default();
        if size > self.limit {
            return Err(too_large(key, size, self.limit));
        }
        let content_type = output.content_type().map(str::to_string);
        let modified = output.last_modified().and_then(timestamp);
        let note_key = (output.metadata())
            .and_then(|metadata| metadata.get(NOTE_KEY_METADATA))
            .cloned();
        let body = output.body.collect().await.map_err(|error| {
            BackendError::unavailable().with_code(format!("{GET_OBJECT} {key}: {error}"))
        })?;
        let mut object = S3Object::new(key.to_string(), path, body.into_bytes().to_vec());
        object.content_type = content_type;
        object.modified = modified;
        object.note_key = note_key;
        Ok(object)
    }
}

impl S3Ops {
    /// Write `body` at `key`, which a write-back prefix of the source names,
    /// with the `stash_key` of a note as its metadata. A write of the same key
    /// again replaces the object, so a retry keeps one.
    pub(crate) async fn put(
        &self,
        key: &str,
        body: Vec<u8>,
        content_type: &str,
        note_key: Option<&str>,
    ) -> Result<()> {
        let mut request = (self.client.put_object())
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .body(body.into());
        if let Some(note_key) = note_key {
            request = request.metadata(NOTE_KEY_METADATA, note_key);
        }
        Box::pin(sent(PUT_OBJECT, request.send())).await?;
        Ok(())
    }
}

/// Why the mount does not download `key`. A refresh that gets it keeps the
/// file that the mount holds.
pub(crate) fn too_large(key: &str, size: u64, limit: u64) -> BackendError {
    BackendError::resource_too_large().with_code(format!(
        "{key} is {size} bytes, over the source's max_object_bytes of {limit}, so it is not downloaded"
    ))
}

fn timestamp(at: &aws_smithy_types::DateTime) -> Option<Timestamp> {
    SystemTime::try_from(*at).ok().map(Timestamp)
}

/// `request`, in a `request` span that ends with the kind of its error, or as
/// unsent when the request never left.
async fn sent<T, E>(
    api: &str,
    request: impl Future<Output = std::result::Result<T, SdkError<E, Response>>>,
) -> Result<T>
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    observed_request_with(
        api,
        async {
            request
                .await
                .map_err(|error| (never_left(&error), backend_error(api, error)))
        },
        |(unsent, error)| if *unsent { UNSENT } else { error.kind.label() },
    )
    .await
    .map_err(|(_, error)| error)
}

/// Whether `error` happened before any byte went to S3: the request could not
/// be built, or the connector failed for a reason that is not the network,
/// such as no credentials.
fn never_left<E>(error: &SdkError<E, Response>) -> bool {
    match error {
        SdkError::ConstructionFailure(_) => true,
        SdkError::DispatchFailure(failure) => failure
            .as_connector_error()
            .is_some_and(|connector| connector.is_other()),
        _ => false,
    }
}

/// `error` as a [`BackendError`]. An answer of S3 gets its kind from its HTTP
/// status, because S3 names its errors with codes of its own, such as
/// `NoSuchKey` and `SlowDown`.
fn backend_error<E>(api: &str, error: SdkError<E, Response>) -> BackendError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    let kind = match &error {
        SdkError::ServiceError(context) => {
            let detail = match (context.err().code(), context.err().message()) {
                (Some(code), Some(message)) => format!("{api}: {code}: {message}"),
                (Some(code), None) => format!("{api}: {code}"),
                _ => format!("{api}: {}", DisplayErrorContext(context.err())),
            };
            return BackendError::from_status(context.raw().status().as_u16(), &detail);
        }
        SdkError::TimeoutError(_) => BackendError::timeout(),
        SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => BackendError::unavailable(),
        SdkError::ConstructionFailure(_) => BackendError::validation(),
        _ => BackendError::unavailable(),
    };
    kind.with_code(format!("{api}: {}", DisplayErrorContext(&error)))
}
