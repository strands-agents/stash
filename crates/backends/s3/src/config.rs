//! The table of an S3 source, for example `[sources.docs]` with
//! `kind = "s3"`.

use std::num::{NonZeroU64, NonZeroUsize};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use stash_backend::{EndpointAuth, NonBlank, Region, endpoint_url};

/// The largest object that the mount downloads when the source sets no
/// `max_object_bytes`: 10 MiB, which holds most images and PDFs.
pub(crate) const DEFAULT_MAX_OBJECT_BYTES: u64 = 10 * 1024 * 1024;

/// Why each `auth` but `sigv4` is refused.
const NEEDS_SIGV4: &str = "S3 takes only SigV4; set auth = { sigv4 = {} }";

stash_backend::source_config! {
    /// An S3 bucket, and the objects below one prefix. Each object's key below
    /// the prefix is its path below the source's folder.
    pub struct S3Config {
        /// The bucket to show, for example `acme-docs`.
        #[schemars(title = "Bucket")]
        pub bucket: NonBlank,
        /// The region of the bucket, for example `us-east-1`.
        #[schemars(title = "Region")]
        pub region: Region,
        /// Show only the keys below this prefix, for example `docs/`. It
        /// ends with `/`. With none, the whole bucket shows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Prefix")]
        pub prefix: Option<NonBlank>,
        /// How each request is signed: `sigv4`, with a named profile or the
        /// default credential chain of the host.
        #[schemars(title = "Auth", extend("x-suggested" = "sigv4"))]
        pub auth: EndpointAuth,
        /// The URL that each call goes to in place of the S3 endpoint of the
        /// region, for example a VPC endpoint. It addresses the bucket in the
        /// path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Endpoint URL", extend("x-advanced" = true))]
        pub endpoint: Option<String>,
        /// The largest object that the mount downloads, in bytes, checked
        /// from the listing's size. A larger object is not downloaded. With
        /// none, 10 MiB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Largest object (bytes)", extend("x-advanced" = true))]
        pub max_object_bytes: Option<NonZeroU64>,
        /// What to load when the mount starts. With none, the mount loads
        /// nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(title = "Prefetch", extend("x-advanced" = true))]
        pub prefetch: Vec<S3Prefetch>,
    }
}

/// The objects below one folder of the source, to load at start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct S3Prefetch {
    /// A folder below the source's prefix, as the mount shows it, for example
    /// `runbooks/` for the keys below `docs/runbooks/` with the prefix `docs/`,
    /// or `/` for the top of the source. It ends with `/`.
    #[schemars(title = "From")]
    pub from: NonBlank,
    /// The most objects to load. Each one is a download when the mount has none
    /// of the source's files, such as at its first start.
    #[schemars(title = "Limit")]
    pub limit: NonZeroUsize,
}

impl S3Config {
    /// The prefix of the keys that the source shows: empty, or text that
    /// ends with `/`.
    pub(crate) fn read_prefix(&self) -> &str {
        self.prefix.as_deref().unwrap_or_default()
    }

    /// The key of `path`, a path below the prefix: with the prefix `docs/`,
    /// `runbooks/deploy.md` is `docs/runbooks/deploy.md`, and `/` is `docs/`.
    pub(crate) fn key_of(&self, path: &str) -> String {
        format!("{}{}", self.read_prefix(), path.trim_start_matches('/'))
    }

    pub(crate) fn max_object_bytes(&self) -> u64 {
        self.max_object_bytes
            .map_or(DEFAULT_MAX_OBJECT_BYTES, NonZeroU64::get)
    }

    /// The checks between keys: SigV4, the endpoint's URL, and the folder of
    /// each prefix.
    pub(crate) fn check(&self) -> Result<(), String> {
        if !matches!(self.auth, EndpointAuth::SigV4(_)) {
            return Err(NEEDS_SIGV4.into());
        }
        if let Some(url) = &self.endpoint {
            endpoint_url(url).map_err(|error| format!("endpoint: {error}"))?;
        }
        if let Some(prefix) = &self.prefix {
            folder("prefix", prefix)?;
        }
        for (i, prefetch) in self.prefetch.iter().enumerate() {
            let key = format!("prefetch[{i}].from");
            if prefetch.from.as_str() != "/" {
                folder(&key, &prefetch.from)
                    .map_err(|error| format!("{error}, or `/` for the top of the source"))?;
            }
        }
        Ok(())
    }
}

/// `value` names a folder: it ends with `/`, does not start with one, and
/// has no empty, `.`, or `..` part.
pub(crate) fn folder(key: &str, value: &str) -> Result<(), String> {
    let Some(inner) = value.strip_suffix('/') else {
        return Err(format!(
            "{key} {value:?} must end with `/`, as a folder does"
        ));
    };
    if inner
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!(
            "{key} {value:?} must be a folder such as `runbooks/`, with no empty, `.`, or `..` part"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(table: &str) -> S3Config {
        toml::from_str(table).unwrap()
    }

    #[test]
    fn a_source_needs_sigv4_and_folders_that_end_with_a_slash() {
        let signed = "bucket = \"b\"\nregion = \"us-east-1\"\nauth = { sigv4 = {} }\n";
        assert_eq!(parse(signed).check(), Ok(()));
        let missing = toml::from_str::<S3Config>("bucket = \"b\"\nregion = \"us-east-1\"\n");
        assert!(
            missing
                .unwrap_err()
                .to_string()
                .contains("missing field `auth`"),
            "auth is required"
        );
        let unsigned = parse("bucket = \"b\"\nregion = \"us-east-1\"\nauth = { none = {} }\n");
        assert_eq!(unsigned.check(), Err(NEEDS_SIGV4.to_string()));
        let no_slash = parse(&format!("{signed}prefix = \"runbooks\"\n"));
        assert!(no_slash.check().unwrap_err().contains("must end with `/`"));
        let up = parse(&format!(
            "{signed}prefetch = [{{ from = \"../x/\", limit = 1 }}]\n"
        ));
        let error = up.check().unwrap_err();
        assert!(error.starts_with("prefetch[0].from"), "{error}");
        assert!(
            error.ends_with("or `/` for the top of the source"),
            "{error}"
        );
        let top = parse(&format!(
            "{signed}prefetch = [{{ from = \"/\", limit = 1 }}]\n"
        ));
        assert_eq!(top.check(), Ok(()), "`/` is the top of the source");
    }

    #[test]
    fn a_path_is_its_key_below_the_prefix() {
        let docs = parse(
            "bucket = \"b\"\nregion = \"us-east-1\"\nprefix = \"docs/\"\nauth = { sigv4 = {} }\n",
        );
        assert_eq!(docs.key_of("runbooks/deploy.md"), "docs/runbooks/deploy.md");
        assert_eq!(
            docs.key_of("docs/x.md"),
            "docs/docs/x.md",
            "a path that starts with the prefix is still a path"
        );
        assert_eq!(docs.key_of("runbooks/"), "docs/runbooks/");
        assert_eq!(docs.key_of("/"), "docs/", "the top of the source");
        let bucket = parse("bucket = \"b\"\nregion = \"us-east-1\"\nauth = { sigv4 = {} }\n");
        assert_eq!(bucket.key_of("runbooks/deploy.md"), "runbooks/deploy.md");
    }
}
