//! The `s3` source: its start, its capabilities, and its tools.

use stash_backend::{
    BackendDirPath, BackendError, BackendId, CapabilitySet, EndpointAuth, FileProjection, Gets,
    HydrationPlan, Ingests, Invocation, InvokeResult, Invokes, ListRequest, Lists, NamespaceScope,
    Page, Result, SharedClients, Source, ToolDescriptor, WriteBack, WriteItem,
};

use crate::config::S3Config;
use crate::ops::{S3Ops, Skip, Skipped};
use crate::{tool, write};

pub struct S3 {
    config: S3Config,
    ops: S3Ops,
}

impl S3 {
    /// The source of `config`, with the calls of `sdk`, which show no key
    /// below the prefix of the turns that it writes.
    fn of(config: S3Config, sdk: &aws_config::SdkConfig) -> S3 {
        let ops = S3Ops::new(
            sdk,
            &config.bucket,
            config.read_prefix(),
            config.max_object_bytes(),
            config.endpoint.as_deref(),
        )
        .with_hidden(config.hidden_prefixes());
        S3 { config, ops }
    }
}

impl Source for S3 {
    type Config = S3Config;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().list().get().ingest().invoke();

    fn validate_config(config: &S3Config) -> std::result::Result<(), String> {
        config.check()
    }

    async fn init(config: S3Config, clients: &SharedClients) -> Result<Self> {
        let EndpointAuth::SigV4(credentials) = &config.auth else {
            return Err(BackendError::validation().with_code("S3 takes only SigV4"));
        };
        let sdk = clients
            .aws(credentials)
            .sdk_config(config.region.as_str())
            .await;
        Ok(S3::of(config, &sdk))
    }

    fn source_description(&self) -> Option<String> {
        let prefix = self.config.read_prefix();
        Some(format!(
            "Bucket: {} ({})\nPrefix: {}\nEach file is the object whose key is the prefix and then the file's path below this folder, with the bytes that the bucket keeps. An object over {} bytes is not downloaded.\nThis folder holds only the objects that `prefetch` loaded or `get_object` fetched, not the whole bucket: `list_objects` lists a folder as the bucket has it, and `get_object` fetches an object that is not here by its path.\n",
            self.config.bucket,
            self.config.region.as_str(),
            if prefix.is_empty() {
                "(the whole bucket)"
            } else {
                prefix
            },
            self.config.max_object_bytes(),
        ))
    }

    fn hydration_plan(&self) -> HydrationPlan {
        let listings = (self.config.prefetch.iter())
            .filter_map(|prefetch| {
                let dir = match prefetch.from.trim_matches('/') {
                    "" => BackendDirPath::root(),
                    folder => BackendDirPath::parse(folder).ok()?,
                };
                Some(ListRequest::in_scope(NamespaceScope::Subtree(dir)).with_limit(prefetch.limit))
            })
            .collect();
        HydrationPlan::default().with_listings(listings)
    }
}

impl Lists for S3 {
    async fn list(&self, request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
        if !request.filters.is_empty() {
            return Err(BackendError::unsupported().with_code("S3 lists no metadata filter"));
        }
        // A folder of the request is a path of the mount, below the prefix.
        let prefix = self.config.read_prefix();
        let (folder, direct) = match &request.scope {
            NamespaceScope::All => (prefix.to_string(), false),
            NamespaceScope::Exact(dir) if dir.is_root() => (prefix.to_string(), true),
            NamespaceScope::Exact(dir) => (format!("{prefix}{dir}/"), true),
            NamespaceScope::Subtree(dir) if dir.is_root() => (prefix.to_string(), false),
            NamespaceScope::Subtree(dir) => (format!("{prefix}{dir}/"), false),
        };
        let max = request.limit.map(std::num::NonZeroUsize::get);
        let listed = Box::pin(self.ops.list(&folder, direct, request.cursor.as_ref(), max)).await?;
        for line in skip_lines(&self.config, &folder, &listed.skipped) {
            tracing::warn!("{line}");
        }
        Ok(Page {
            items: listed.objects,
            next: listed.next,
        }
        .boxed())
    }
}

/// The log lines of the keys of a listing of `folder` that the mount does not
/// show: one line for each reason, with each key, so that a user can tell a
/// key that is too large from one that is not a path or that the credentials
/// may not read.
fn skip_lines(config: &S3Config, folder: &str, skipped: &[Skipped]) -> Vec<String> {
    let bucket = config.bucket.as_str();
    let mut over = Vec::new();
    let mut not_paths = Vec::new();
    let mut unreadable = Vec::new();
    for skipped in skipped {
        let key = &skipped.key;
        match &skipped.why {
            // The error names the key and its size.
            Skip::OverLimit(error) => over.push(error.to_string()),
            Skip::NotAPath => not_paths.push(key.clone()),
            Skip::Unreadable(error) => unreadable.push(format!("{key}: {error}")),
        }
    }
    [
        (over, "too large"),
        (not_paths, "not a file path"),
        (unreadable, "which could not be read"),
    ]
    .into_iter()
    .filter(|(keys, _)| !keys.is_empty())
    .map(|(keys, why)| {
        format!(
            "s3 {bucket}: not showing {} keys below {folder:?}, {why}: {keys:?}",
            keys.len()
        )
    })
    .collect()
}

impl Gets for S3 {
    async fn get(&self, id: &BackendId) -> Result<Box<dyn FileProjection>> {
        Ok(Box::new(Box::pin(self.ops.get(id)).await?))
    }
}

impl Ingests for S3 {
    /// The bucket, its region, and the endpoint that each write goes to, and
    /// the prefix of `what`.
    fn destination(config: &S3Config, what: WriteBack) -> Option<Vec<String>> {
        let write = match what {
            WriteBack::Trajectory => config.write.trajectory.as_ref()?,
            WriteBack::Notes => config.write.notes.as_ref()?,
        };
        Some(vec![
            config.bucket.to_string(),
            config.region.as_str().to_string(),
            config.endpoint.clone().unwrap_or_default(),
            write.prefix.to_string(),
        ])
    }

    async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
        let (key, body, content_type, note_key) = match item {
            WriteItem::Trajectory(batch) => {
                let write = self.config.write.trajectory.as_ref().ok_or_else(|| {
                    BackendError::unsupported().with_code("this source writes no turns")
                })?;
                let token = batch.token_for(&[&self.config.bucket, &write.prefix]);
                let (key, body) = write::turns(&write.prefix, &token, batch)?;
                (key, body, "application/json", None)
            }
            WriteItem::Note { note, record } => {
                let write = self.config.write.notes.as_ref().ok_or_else(|| {
                    BackendError::unsupported().with_code("this source takes no notes")
                })?;
                let key = match record {
                    Some(record) => record.to_string(),
                    None => write::note_key(&write.prefix, note),
                };
                (
                    key,
                    note.text.clone().into_bytes(),
                    "text/markdown",
                    Some(note.key()),
                )
            }
        };
        Box::pin(self.ops.put(&key, body, content_type, note_key.as_deref())).await?;
        Ok(BackendId::from(key))
    }
}

impl Invokes for S3 {
    fn tools(&self) -> Vec<ToolDescriptor> {
        vec![tool::list_objects(), tool::get_object()]
    }

    async fn invoke(&self, call: &Invocation<'_>) -> Result<InvokeResult> {
        match call.tool {
            tool::GET_OBJECT => {
                let key = self.config.key_of(tool::path_of(call.input)?);
                let object = Box::pin(self.ops.get(&key)).await?;
                Ok(tool::result(object))
            }
            tool::LIST_OBJECTS => {
                let (folder, cursor) = tool::folder_of(call.input)?;
                let folder = self.config.key_of(folder);
                let listing = Box::pin(self.ops.list_page(&folder, cursor)).await?;
                Ok(tool::listed(listing))
            }
            name => Err(BackendError::unsupported().with_code(format!("no tool is named {name}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use aws_config::{BehaviorVersion, Region, SdkConfig};
    use aws_credential_types::Credentials;
    use aws_credential_types::provider::SharedCredentialsProvider;
    use stash_backend::stub::{StubEndpoint, StubResponse};
    use stash_backend::{BackendErrorKind, testing};

    use super::*;

    /// The SDK config of a test: fixed keys, so no test reads a profile of
    /// the host.
    fn sdk() -> SdkConfig {
        SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "AKIDTEST", "secret", None, None, "test",
            )))
            .build()
    }

    fn source(stub: &StubEndpoint, limit: u64) -> S3 {
        let config: S3Config = toml::from_str(&format!(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = {{ sigv4 = {{}} }}\nendpoint = \"{}\"\n",
            stub.base_url()
        ))
        .unwrap();
        let ops = S3Ops::new(&sdk(), "acme", "docs/", limit, Some(stub.base_url()));
        S3 { config, ops }
    }

    fn listing(keys: &[(&str, u64)], next: Option<&str>) -> StubResponse {
        let contents: String = (keys.iter())
            .map(|(key, size)| {
                format!(
                    "<Contents><Key>{key}</Key><Size>{size}</Size><LastModified>2026-12-01T10:00:00.000Z</LastModified></Contents>"
                )
            })
            .collect();
        let next = next.map_or(String::new(), |token| {
            format!("<NextContinuationToken>{token}</NextContinuationToken>")
        });
        let mut response = StubResponse::status(
            200,
            &format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>acme</Name><IsTruncated>{}</IsTruncated>{next}{contents}</ListBucketResult>",
                !next.is_empty()
            ),
        );
        response.content_type = "application/xml".into();
        response
    }

    fn object(body: &str, content_type: &str) -> StubResponse {
        let mut response = StubResponse::status(200, body)
            .with_header("last-modified", "Mon, 01 Dec 2026 10:00:00 GMT");
        response.content_type = content_type.into();
        response
    }

    #[tokio::test]
    async fn a_listing_gives_each_object_at_its_key_below_the_prefix_with_its_bytes() {
        let stub = StubEndpoint::serving(vec![
            listing(
                &[
                    ("docs/runbooks/Deploy.md", 8),
                    ("docs/runbooks/", 0),
                    ("docs/a//b.md", 1),
                    ("docs/big.pdf", 999),
                ],
                Some("page-2"),
            ),
            object("# Deploy", "text/markdown"),
        ])
        .await;
        let source = source(&stub, 100);

        let page = source
            .list(&ListRequest::new().with_limit(NonZeroUsize::new(10).unwrap()))
            .await
            .unwrap();

        let files: Vec<_> = (page.items.iter())
            .map(|record| testing::render(record.as_ref()).unwrap())
            .collect();
        let paths: Vec<String> = files.iter().map(|file| file.path.to_string()).collect();
        assert_eq!(
            paths,
            ["runbooks/Deploy.md"],
            "the path is the key below the prefix, which keeps its case; a folder marker, a key that is not a path, and an object over the limit are left out"
        );
        assert_eq!(&files[0].content.as_ref().unwrap().bytes[..], b"# Deploy");
        assert_eq!(&*files[0].id, "docs/runbooks/Deploy.md");
        assert_eq!(page.next.as_ref().map(|next| next.as_str()), Some("page-2"));
        let calls = stub.requests();
        assert_eq!(
            calls.len(),
            2,
            "one listing and one download, none of the large object"
        );
        assert!(calls[0].path.contains("list-type=2"), "{}", calls[0].path);
        assert!(
            calls[0].path.contains("prefix=docs%2F"),
            "{}",
            calls[0].path
        );
        assert!(
            calls[1].path.starts_with("/acme/docs/runbooks/Deploy.md"),
            "{}",
            calls[1].path
        );
    }

    #[tokio::test]
    async fn a_listing_of_a_folder_lists_the_keys_below_it_and_resumes_at_its_cursor() {
        let stub = StubEndpoint::serving(vec![listing(&[], None)]).await;
        let source = source(&stub, 100);
        let folder = BackendDirPath::parse("runbooks").unwrap();
        let mut request = ListRequest::in_scope(NamespaceScope::Exact(folder));
        request.cursor = Some(stash_backend::Cursor::new("page-2"));

        source.list(&request).await.unwrap();

        let path = &stub.requests()[0].path;
        assert!(path.contains("prefix=docs%2Frunbooks%2F"), "{path}");
        assert!(
            path.contains("delimiter=%2F"),
            "only the folder itself: {path}"
        );
        assert!(path.contains("continuation-token=page-2"), "{path}");
    }

    #[tokio::test]
    async fn an_object_that_cannot_be_read_is_left_out_and_a_page_of_none_fails() {
        let denied = "<Error><Code>AccessDenied</Code><Message>kms</Message></Error>";
        let keys = [("docs/a.md", 3), ("docs/b.md", 3)];
        let stub = StubEndpoint::serving(vec![
            listing(&keys, None),
            object("# A", "text/markdown"),
            StubResponse::status(403, denied),
        ])
        .await;
        let only_denied = StubEndpoint::serving(vec![
            listing(&[("docs/b.md", 3)], None),
            StubResponse::status(403, denied),
        ])
        .await;
        let page = source(&stub, 100).list(&ListRequest::new()).await.unwrap();
        let none_readable = source(&only_denied, 100).list(&ListRequest::new()).await;

        let ids: Vec<&str> = page.items.iter().map(|record| record.id()).collect();
        assert_eq!(ids, ["docs/a.md"], "the readable object stays");
        assert_eq!(
            none_readable.err().unwrap().kind,
            BackendErrorKind::AccessDenied,
            "credentials that may list but not get fail the listing"
        );
    }

    #[tokio::test]
    async fn a_transient_failure_retries_its_object_alone_and_fails_the_page_when_it_lasts() {
        use stash_backend::{AnySource, Intervals, Mounted};
        let slow = || StubResponse::status(503, "<Error><Code>SlowDown</Code></Error>");
        let keys = [("docs/a.md", 3), ("docs/b.md", 3)];
        let once = StubEndpoint::serving(vec![
            listing(&keys, None),
            object("# A", "text/markdown"),
            slow(),
            object("# B", "text/markdown"),
        ])
        .await;
        // Each try of the page that hydration makes through `Mounted`: the
        // listing, `a`, and three tries of `b`.
        let page_try = || {
            vec![
                listing(&keys, None),
                object("# A", "text/markdown"),
                slow(),
                slow(),
                slow(),
            ]
        };
        let lasting = StubEndpoint::serving([page_try(), page_try(), page_try()].concat()).await;

        let read = Mounted::new(source(&once, 100), Intervals::default(), &[])
            .list(&ListRequest::new())
            .await
            .unwrap();
        let failed = Mounted::new(source(&lasting, 100), Intervals::default(), &[])
            .list(&ListRequest::new())
            .await;

        let ids: Vec<&str> = read.items.iter().map(|entry| &*entry.id).collect();
        assert_eq!(ids, ["docs/a.md", "docs/b.md"], "b is read on its retry");
        assert_eq!(
            once.requests().len(),
            4,
            "one listing, a once, b twice: one retry downloads no other object again"
        );
        assert!(
            failed.err().unwrap().is_transient(),
            "a failure that lasts fails the page, so hydration names it"
        );
        assert_eq!(
            lasting.requests().len(),
            15,
            "Mounted tries the page three times, and each try tries b three times"
        );
    }

    #[test]
    fn the_log_names_each_key_that_does_not_show_with_why() {
        let config: S3Config = toml::from_str(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = { sigv4 = {} }\nmax_object_bytes = 100\n",
        )
        .unwrap();
        let skipped = |key: &str, why| Skipped {
            key: key.to_string(),
            why,
        };

        let lines = skip_lines(
            &config,
            "docs/runbooks/",
            &[
                skipped(
                    "docs/runbooks/dump.tar",
                    Skip::OverLimit(crate::ops::too_large("docs/runbooks/dump.tar", 999, 100)),
                ),
                skipped("docs/runbooks/a//b.md", Skip::NotAPath),
                skipped(
                    "docs/runbooks/secret.md",
                    Skip::Unreadable(BackendError::from_status(403, "GetObject: AccessDenied")),
                ),
            ],
        );

        assert_eq!(lines.len(), 3, "one line for each reason: {lines:?}");
        assert!(lines[0].contains("too large: "), "{}", lines[0]);
        assert!(
            lines[0].contains(
                "docs/runbooks/dump.tar is 999 bytes, over the source's max_object_bytes of 100"
            ),
            "{}",
            lines[0]
        );
        assert!(lines[1].contains("not a file path"), "{}", lines[1]);
        assert!(lines[1].contains("docs/runbooks/a//b.md"), "{}", lines[1]);
        assert!(lines[2].contains("which could not be read"), "{}", lines[2]);
        assert!(
            lines[2].contains(
                "docs/runbooks/secret.md: access denied (HTTP 403: GetObject: AccessDenied)"
            ),
            "{}",
            lines[2]
        );
        assert!(
            skip_lines(&config, "docs/", &[]).is_empty(),
            "no line when every key shows"
        );
    }

    #[tokio::test]
    async fn an_object_that_grew_over_the_limit_after_the_listing_is_skipped_as_over_the_limit() {
        let stub = StubEndpoint::serving(vec![
            listing(&[("docs/a.md", 3), ("docs/big.txt", 50)], None),
            object("# A", "text/markdown"),
            object(&"x".repeat(200), "text/plain"),
        ])
        .await;

        let listed = source(&stub, 100)
            .ops
            .list("docs/", false, None, None)
            .await
            .unwrap();

        let [skipped] = listed.skipped.as_slice() else {
            panic!("one skipped key");
        };
        assert_eq!(skipped.key, "docs/big.txt");
        let Skip::OverLimit(error) = &skipped.why else {
            panic!("over the limit, not unreadable");
        };
        assert_eq!(error.kind, BackendErrorKind::ResourceTooLarge);
        assert_eq!(listed.objects.len(), 1, "the other object stays");
    }

    #[tokio::test]
    async fn a_later_page_of_no_readable_object_keeps_the_pages_before_it() {
        let denied = "<Error><Code>AccessDenied</Code><Message>kms</Message></Error>";
        let stub = StubEndpoint::serving(vec![
            listing(&[("docs/c.md", 3)], Some("page-3")),
            StubResponse::status(403, denied),
        ])
        .await;
        let cursor = stash_backend::Cursor::new("page-2");

        let listed = source(&stub, 100)
            .ops
            .list("docs/", false, Some(&cursor), None)
            .await
            .unwrap();

        assert!(listed.objects.is_empty(), "c is left out");
        assert_eq!(
            listed.next,
            Some(stash_backend::Cursor::new("page-3")),
            "an empty page, not an error, with its next cursor: the listing goes on and keeps what it has"
        );
    }

    #[tokio::test]
    async fn a_get_whose_download_is_too_slow_times_out() {
        let stub = StubEndpoint::serving(vec![
            object("# Deploy", "text/markdown").with_body_delay(Duration::from_millis(500)),
        ])
        .await;
        let mut source = source(&stub, 100);
        source.ops = source.ops.with_call_timeout(Duration::from_millis(100));

        let error = source
            .get(&BackendId::from("docs/runbooks/Deploy.md"))
            .await
            .err()
            .unwrap();

        assert_eq!(
            error.kind,
            BackendErrorKind::Timeout,
            "the timeout covers the download, not only the head"
        );
        assert!(error.is_transient(), "a retry may be faster");
    }

    #[tokio::test]
    async fn a_get_outside_the_prefix_is_not_found_and_calls_nothing() {
        let stub = StubEndpoint::serving(Vec::new()).await;
        let source = source(&stub, 100);

        for key in ["other/x.md", "docs/../x.md", "docs/runbooks/", "docs/../"] {
            let error = source.get(&BackendId::from(key)).await.err().unwrap();
            assert_eq!(error.kind, BackendErrorKind::NotFound, "{key}");
        }
        assert!(stub.requests().is_empty());
    }

    #[tokio::test]
    async fn a_missing_object_is_not_found_and_a_denied_one_is_access_denied() {
        let missing = "<Error><Code>NoSuchKey</Code><Message>gone</Message></Error>";
        let denied = "<Error><Code>AccessDenied</Code><Message>no</Message></Error>";
        let stub = StubEndpoint::serving(vec![
            StubResponse::status(404, missing),
            StubResponse::status(403, denied),
        ])
        .await;
        let source = source(&stub, 100);

        let gone = source
            .get(&BackendId::from("docs/x.md"))
            .await
            .err()
            .unwrap();
        let no = source
            .get(&BackendId::from("docs/y.md"))
            .await
            .err()
            .unwrap();

        assert_eq!(gone.kind, BackendErrorKind::NotFound);
        assert_eq!(no.kind, BackendErrorKind::AccessDenied);
    }

    fn writer(stub: &StubEndpoint) -> S3 {
        let config: S3Config = toml::from_str(&format!(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = {{ sigv4 = {{}} }}\nendpoint = \"{}\"\nwrite.trajectory = {{ prefix = \"stash/turns/\" }}\nwrite.notes = {{ prefix = \"stash/notes/\" }}\n",
            stub.base_url()
        ))
        .unwrap();
        let ops = S3Ops::new(&sdk(), "acme", "docs/", 100, Some(stub.base_url()));
        S3 { config, ops }
    }

    #[tokio::test]
    async fn a_batch_sent_again_writes_the_same_key_and_a_note_update_writes_its_record() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::status(200, ""),
            StubResponse::status(200, ""),
            StubResponse::status(200, ""),
        ])
        .await;
        let source = writer(&stub);
        let at = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_796_000_000);
        let batch = stash_backend::TrajectoryBatch::new(
            stash_backend::SessionId::try_from("sess-1".to_string()).unwrap(),
            vec![stash_backend::Turn::new(
                stash_backend::Role::User,
                "hi",
                at,
                "msg_01",
            )],
        );
        let note = stash_backend::NoteCopy {
            store: "store-1".into(),
            name: "sess-1/deploy-steps".into(),
            text: "# Deploy steps".into(),
            saved_at: at,
        };
        // Not the key that a new copy would get, so the update shows that it
        // writes its record.
        let record = BackendId::from("stash/notes/old-store/sess-1/deploy-steps.md");

        let first = source.ingest(WriteItem::Trajectory(&batch)).await.unwrap();
        let again = source.ingest(WriteItem::Trajectory(&batch)).await.unwrap();
        let updated = source
            .ingest(WriteItem::Note {
                note: &note,
                record: Some(&record),
            })
            .await
            .unwrap();

        assert_eq!(first, again, "a retry writes the same object");
        assert!(
            first.starts_with("stash/turns/2026-11-30/sess-1/"),
            "{first}"
        );
        assert_eq!(updated, record);
        let calls = stub.requests();
        assert_eq!(calls[0].method, "PUT");
        assert!(
            calls[0].path.starts_with(&format!("/acme/{first}")),
            "{}",
            calls[0].path
        );
        assert!(
            calls[0].body.contains("\"session\":\"sess-1\""),
            "{}",
            calls[0].body
        );
        assert!(
            calls[2]
                .path
                .starts_with("/acme/stash/notes/old-store/sess-1/deploy-steps.md"),
            "{}",
            calls[2].path
        );
        assert_eq!(calls[2].body, "# Deploy steps");
        assert_eq!(
            calls[2].header("x-amz-meta-stash-key"),
            Some("store-1:sess-1/deploy-steps"),
            "the copy of a note names its note"
        );
        assert_eq!(
            calls[0].header("x-amz-meta-stash-key"),
            None,
            "a batch of turns names no note"
        );
    }

    #[test]
    fn each_write_back_has_its_own_destination_and_none_without_its_prefix() {
        let config: S3Config = toml::from_str(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = { sigv4 = {} }\nwrite.notes = { prefix = \"stash/notes/\" }\n",
        )
        .unwrap();

        assert_eq!(S3::destination(&config, WriteBack::Trajectory), None);
        assert_eq!(
            S3::destination(&config, WriteBack::Notes),
            Some(vec![
                "acme".into(),
                "us-east-1".into(),
                String::new(),
                "stash/notes/".into()
            ])
        );
    }

    #[tokio::test]
    async fn get_object_makes_the_file_and_the_record_of_its_key_as_a_listing_does() {
        use stash_backend::{AnySource, Intervals, Mounted};
        let stub = StubEndpoint::serving(vec![object("# Deploy", "text/markdown")]).await;
        let s3 = source(&stub, 100);
        let writes = S3::CAPABILITIES.write_backs(&s3.config);
        let mounted = Mounted::new(s3, Intervals::default(), &writes);
        let input = serde_json::json!({ "path": "runbooks/Deploy.md" });

        let tools = mounted.tools();
        let folder = mounted
            .invoke("get_object", &input, std::time::SystemTime::UNIX_EPOCH)
            .await
            .unwrap();

        assert!(tools[0].read_only, "a hydration plan may call it");
        assert!(!folder.is_generic(), "no `_tools_results/` folder");
        let [record] = folder.records.as_slice() else {
            panic!("one record: {:?}", folder.records);
        };
        assert_eq!(
            record.presentation,
            stash_backend::Presentation::Preview,
            "the object prints as its path and its preview"
        );
        assert_eq!(&*record.entry.id, "docs/runbooks/Deploy.md");
        assert_eq!(
            record.entry.path.to_string(),
            "runbooks/Deploy.md",
            "the path is the key below the prefix"
        );
        assert_eq!(
            &record.entry.content.as_ref().unwrap().bytes[..],
            b"# Deploy"
        );
        assert_eq!(
            record.lifecycle,
            stash_backend::RecordLifecycle::Refreshed,
            "a refresh fetches the object again"
        );
        assert_eq!(folder.summary, "fetched docs/runbooks/Deploy.md");
    }

    #[tokio::test]
    async fn a_get_of_an_object_over_the_limit_fails_with_why_and_keeps_no_file() {
        let stub = StubEndpoint::serving(vec![object(&"x".repeat(200), "text/plain")]).await;
        let source = source(&stub, 100);

        let error = source
            .get(&BackendId::from("docs/big.txt"))
            .await
            .err()
            .unwrap();

        assert_eq!(
            error.kind,
            BackendErrorKind::ResourceTooLarge,
            "a refresh keeps the file it holds"
        );
        assert!(!error.is_transient(), "a retry does not make it smaller");
        assert!(
            error
                .to_string()
                .starts_with("resource exceeds size limit ("),
            "{error}"
        );
        let why = error.to_string();
        assert!(
            why.contains("200 bytes, over the source's max_object_bytes of 100"),
            "{why}"
        );
    }

    #[tokio::test]
    async fn the_page_of_the_source_says_that_its_folder_is_not_the_whole_bucket() {
        let stub = StubEndpoint::serving(Vec::new()).await;

        let page = source(&stub, 100).source_description().unwrap();

        assert!(page.contains("Prefix: docs/"), "{page}");
        assert!(
            page.contains(
                "holds only the objects that `prefetch` loaded or `get_object` fetched, not the whole bucket"
            ),
            "{page}"
        );
        assert!(
            page.contains("`list_objects` lists a folder as the bucket has it"),
            "{page}"
        );
    }

    #[tokio::test]
    async fn get_object_of_a_path_out_of_the_prefix_fails_and_calls_nothing() {
        use stash_backend::{AnySource, Intervals, Mounted};
        let stub = StubEndpoint::serving(Vec::new()).await;
        let s3 = source(&stub, 100);
        let writes = S3::CAPABILITIES.write_backs(&s3.config);
        let mounted = Mounted::new(s3, Intervals::default(), &writes);

        let folder = mounted
            .invoke(
                "get_object",
                &serde_json::json!({ "path": "../secrets/keys.txt" }),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await
            .unwrap();

        assert!(folder.is_error());
        assert!(folder.is_generic(), "the folder of the error");
        assert!(stub.requests().is_empty());
    }

    fn listing_with_folders(keys: &[(&str, u64)], folders: &[&str]) -> StubResponse {
        let mut response = listing(keys, Some("page-2"));
        let common: String = (folders.iter())
            .map(|folder| format!("<CommonPrefixes><Prefix>{folder}</Prefix></CommonPrefixes>"))
            .collect();
        response.body = response.body.replace(
            "</ListBucketResult>",
            &format!("{common}</ListBucketResult>"),
        );
        response
    }

    #[tokio::test]
    async fn list_objects_writes_one_page_of_the_folder_and_downloads_no_object() {
        use stash_backend::{AnySource, Intervals, Mounted};
        let stub = StubEndpoint::serving(vec![listing_with_folders(
            &[
                ("docs/runbooks/Deploy.md", 8),
                ("docs/runbooks/dump.tar", 999),
            ],
            &[
                "docs/runbooks/legacy/",
                "docs/runbooks/a//",
                &format!("docs/runbooks/{}/", "a".repeat(300)),
            ],
        )])
        .await;
        let s3 = source(&stub, 100);
        let writes = S3::CAPABILITIES.write_backs(&s3.config);
        let mounted = Mounted::new(s3, Intervals::default(), &writes);

        let folder = mounted
            .invoke(
                "list_objects",
                &serde_json::json!({ "folder": "runbooks/" }),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await
            .unwrap();

        let [record] = folder.records.as_slice() else {
            panic!("one page: {:?}", folder.records);
        };
        assert_eq!(
            record.presentation,
            stash_backend::Presentation::Inline,
            "the page prints whole"
        );
        assert_eq!(
            record.lifecycle,
            stash_backend::RecordLifecycle::Snapshot,
            "no refresh fetches a page again"
        );
        assert_eq!(
            record.entry.path.to_string(),
            "_listings/runbooks/_folder.md"
        );
        let page =
            String::from_utf8(record.entry.content.as_ref().unwrap().bytes.to_vec()).unwrap();
        assert!(page.contains("- `runbooks/legacy/`"), "{page}");
        assert!(!page.contains("a//"), "a folder that is not one: {page}");
        assert!(
            !page.contains(&"a".repeat(300)),
            "a folder whose name is too long for a local path: {page}"
        );
        assert!(
            page.contains("\"cursor\": \"2:page-2\""),
            "the cursor of the next page: {page}"
        );
        assert!(page.contains("- `runbooks/Deploy.md` · 8 bytes"), "{page}");
        assert!(
            page.contains("`runbooks/dump.tar` · 999 bytes · 2026-12-01 · over max_object_bytes"),
            "{page}"
        );
        let calls = stub.requests();
        assert_eq!(calls.len(), 1, "one listing, and no download");
        assert!(
            calls[0].path.contains("prefix=docs%2Frunbooks%2F"),
            "{}",
            calls[0].path
        );
        assert!(calls[0].path.contains("delimiter=%2F"), "{}", calls[0].path);
    }

    #[tokio::test]
    async fn the_next_page_of_a_listing_has_its_own_file_and_resumes_at_the_token_of_s3() {
        use stash_backend::{AnySource, Intervals, Mounted};
        let stub =
            StubEndpoint::serving(vec![listing(&[("docs/many/file-101.md", 11)], None)]).await;
        let s3 = source(&stub, 100);
        let writes = S3::CAPABILITIES.write_backs(&s3.config);
        let mounted = Mounted::new(s3, Intervals::default(), &writes);

        let folder = mounted
            .invoke(
                "list_objects",
                &serde_json::json!({ "folder": "many/", "cursor": "2:page-2" }),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await
            .unwrap();

        let [record] = folder.records.as_slice() else {
            panic!("one page: {:?}", folder.records);
        };
        assert_eq!(record.entry.path.to_string(), "_listings/many/_folder-2.md");
        let page =
            String::from_utf8(record.entry.content.as_ref().unwrap().bytes.to_vec()).unwrap();
        assert!(page.starts_with("# many/ (page 2)\n"), "{page}");
        assert!(
            !page.contains("More:"),
            "the last page names no next one: {page}"
        );
        let path = &stub.requests()[0].path;
        assert!(path.contains("continuation-token=page-2"), "{path}");
    }

    #[tokio::test]
    async fn list_objects_of_a_slash_lists_the_top_of_the_source() {
        let stub = StubEndpoint::serving(vec![listing(&[], None)]).await;
        let source = source(&stub, 100);

        let folder = source
            .invoke(&Invocation {
                tool: "list_objects",
                stem: "list_objects",
                input: &serde_json::json!({ "folder": "/" }),
                at: std::time::SystemTime::UNIX_EPOCH,
            })
            .await
            .unwrap();

        assert_eq!(folder.records.len(), 1, "one page");
        let path = &stub.requests()[0].path;
        assert!(
            path.contains("prefix=docs%2F&") || path.ends_with("prefix=docs%2F"),
            "{path}"
        );
    }

    #[tokio::test]
    async fn list_objects_refuses_a_folder_that_is_not_one_and_calls_nothing() {
        let stub = StubEndpoint::serving(Vec::new()).await;
        let source = source(&stub, 100);

        let call = |input: &serde_json::Value| {
            let input = input.clone();
            let source = &source;
            async move {
                source
                    .invoke(&Invocation {
                        tool: "list_objects",
                        stem: "list_objects",
                        input: &input,
                        at: std::time::SystemTime::UNIX_EPOCH,
                    })
                    .await
            }
        };
        for input in [
            serde_json::json!({ "folder": "../" }),
            serde_json::json!({ "folder": "docs/runbooks" }),
            serde_json::json!({ "folder": "docs/a//" }),
            serde_json::json!({ "folder": 5 }),
            serde_json::json!({ "cursor": 2 }),
            serde_json::json!({ "path": "runbooks/" }),
            serde_json::json!("runbooks/"),
            serde_json::json!({ "folder": format!("{}/", "a".repeat(300)) }),
        ] {
            let error = call(&input).await.err().unwrap();
            assert_eq!(error.kind, BackendErrorKind::Validation, "{input}");
        }
        let made_up = call(&serde_json::json!({ "folder": "docs/", "cursor": "abc" }))
            .await
            .err()
            .unwrap();
        assert_eq!(
            made_up.kind,
            BackendErrorKind::Validation,
            "a cursor names its page"
        );
        assert!(stub.requests().is_empty());
    }

    /// A source of `docs/` that writes its turns to `docs/stash/`, a folder
    /// inside its prefix.
    fn writing_inside(stub: &StubEndpoint) -> S3 {
        let config: S3Config = toml::from_str(&format!(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = {{ sigv4 = {{}} }}\nendpoint = \"{}\"\nmax_object_bytes = 100\nwrite.trajectory = {{ prefix = \"docs/stash/\" }}\n",
            stub.base_url()
        ))
        .unwrap();
        // The constructor of `init`, so these tests check the hiding that ships.
        S3::of(config, &sdk())
    }

    #[tokio::test]
    async fn a_listing_leaves_out_the_folder_that_stash_writes_to_and_downloads_none_of_it() {
        let stub = StubEndpoint::serving(vec![
            listing(
                &[
                    ("docs/runbooks/Deploy.md", 8),
                    ("docs/stash/build-steps.md", 5),
                ],
                None,
            ),
            object("# Deploy", "text/markdown"),
        ])
        .await;
        let source = writing_inside(&stub);

        let page = source
            .list(&ListRequest::new().with_limit(NonZeroUsize::new(10).unwrap()))
            .await
            .unwrap();

        let ids: Vec<&str> = page.items.iter().map(|record| record.id()).collect();
        assert_eq!(ids, ["docs/runbooks/Deploy.md"]);
        assert_eq!(stub.requests().len(), 2, "one listing and one download");
    }

    #[tokio::test]
    async fn list_objects_and_get_object_do_not_show_the_folder_that_stash_writes_to() {
        use stash_backend::{AnySource, Intervals, Mounted};
        let stub = StubEndpoint::serving(vec![listing_with_folders(
            &[("docs/Deploy.md", 8)],
            &["docs/runbooks/", "docs/stash/"],
        )])
        .await;
        let s3 = writing_inside(&stub);
        let writes = S3::CAPABILITIES.write_backs(&s3.config);
        let mounted = Mounted::new(s3, Intervals::default(), &writes);
        let call = |tool: &'static str, input: serde_json::Value| {
            let mounted = &mounted;
            async move {
                mounted
                    .invoke(tool, &input, std::time::SystemTime::UNIX_EPOCH)
                    .await
                    .unwrap()
            }
        };

        let top = call("list_objects", serde_json::json!({})).await;
        let into = call("list_objects", serde_json::json!({ "folder": "stash/" })).await;
        let note = call(
            "get_object",
            serde_json::json!({ "path": "stash/build-steps.md" }),
        )
        .await;

        let [page] = top.records.as_slice() else {
            panic!("one page: {:?}", top.records);
        };
        let page = String::from_utf8(page.entry.content.as_ref().unwrap().bytes.to_vec()).unwrap();
        assert!(page.contains("- `runbooks/`"), "{page}");
        assert!(!page.contains("stash/"), "{page}");
        assert!(into.is_error(), "{}", into.summary);
        assert!(into.summary.contains("Stash writes to"), "{}", into.summary);
        assert!(note.is_error(), "{}", note.summary);
        assert_eq!(stub.requests().len(), 1, "only the first listing is a call");
    }

    #[tokio::test]
    async fn the_copy_of_a_note_that_the_source_reads_back_names_its_note() {
        let note = object("# Build steps", "text/markdown")
            .with_header("x-amz-meta-stash-key", "3f9c0d:sess-1/build-steps");
        let stub = StubEndpoint::serving(vec![note, object("# Deploy", "text/markdown")]).await;
        let source = source(&stub, 100);

        let copy = source
            .get(&BackendId::from(
                "docs/stash/notes/3f9c0d/sess-1/build-steps.md",
            ))
            .await
            .unwrap();
        let other = source
            .get(&BackendId::from("docs/Deploy.md"))
            .await
            .unwrap();

        assert_eq!(copy.note_key(), Some("3f9c0d:sess-1/build-steps"));
        let entry = testing::render(copy.as_ref()).unwrap();
        assert_eq!(entry.key.as_deref(), Some("3f9c0d:sess-1/build-steps"));
        assert_eq!(
            other.note_key(),
            None,
            "an object with no note metadata is no note"
        );
    }

    #[test]
    fn a_prefetch_lists_its_folder_up_to_its_limit_at_start() {
        let config: S3Config = toml::from_str(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nauth = { sigv4 = {} }\nprefetch = [{ from = \"deployment/\", limit = 20 }]\n",
        )
        .unwrap();
        let ops = S3Ops::new(&sdk(), "acme", "", 100, None);

        let plan = S3 { config, ops }.hydration_plan();

        let listings = plan.listings();
        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].limit, NonZeroUsize::new(20));
        assert_eq!(
            listings[0].scope,
            NamespaceScope::Subtree(BackendDirPath::parse("deployment").unwrap())
        );
    }

    #[test]
    fn a_prefetch_names_its_folder_by_its_path_below_the_prefix() {
        let config: S3Config = toml::from_str(
            "bucket = \"acme\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = { sigv4 = {} }\nprefetch = [{ from = \"runbooks/\", limit = 1 }, { from = \"docs/\", limit = 1 }, { from = \"/\", limit = 1 }]\n",
        )
        .unwrap();
        let ops = S3Ops::new(&sdk(), "acme", "docs/", 100, None);

        let plan = S3 { config, ops }.hydration_plan();

        let scopes: Vec<_> = plan
            .listings()
            .iter()
            .map(|listing| &listing.scope)
            .collect();
        let runbooks = NamespaceScope::Subtree(BackendDirPath::parse("runbooks").unwrap());
        let docs = NamespaceScope::Subtree(BackendDirPath::parse("docs").unwrap());
        let all = NamespaceScope::Subtree(BackendDirPath::root());
        assert_eq!(
            scopes,
            [&runbooks, &docs, &all],
            "`docs/` is the folder `docs/docs/`, and `/` is the top"
        );
    }
}
