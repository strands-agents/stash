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
        /// What Stash writes back to the bucket. With none, it writes nothing.
        #[serde(default, skip_serializing_if = "S3Write::is_empty")]
        #[schemars(title = "Write back")]
        pub write: S3Write,
    }
}

/// What Stash writes back to the bucket, each below its own prefix.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct S3Write {
    /// Write the turns of each session below this prefix. With none, no turn
    /// goes. What Stash writes here is never fetched back into the mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Write trajectory")]
    pub trajectory: Option<S3WritePrefix>,
    /// Keep a copy of each note below this prefix. With none, no note goes. If
    /// this prefix is inside the source's prefix, the source reads the copies
    /// back: the mount that saved a note sees its own note, and other mounts
    /// see a file. If it is outside, the copies are not read back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Write notes")]
    pub notes: Option<S3WritePrefix>,
}

impl S3Write {
    pub fn is_empty(&self) -> bool {
        self.trajectory.is_none() && self.notes.is_none()
    }
}

/// Where in the bucket one kind of write goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct S3WritePrefix {
    /// The key prefix to write below, for example `stash/turns/`. It ends
    /// with `/`. It can be a subfolder of the source's prefix or separate from
    /// it, but it cannot contain the source's prefix.
    #[schemars(title = "Prefix")]
    pub prefix: NonBlank,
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

    /// The prefixes that the source shows no key below: the prefix of the
    /// turns that it writes.
    pub(crate) fn hidden_prefixes(&self) -> Vec<String> {
        (self.write.trajectory.iter())
            .map(|write| write.prefix.to_string())
            .collect()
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
        let read = self.read_prefix();
        let writes = [
            ("write.trajectory.prefix", &self.write.trajectory),
            ("write.notes.prefix", &self.write.notes),
        ];
        for (key, write) in writes {
            let Some(write) = write else { continue };
            folder(key, &write.prefix)?;
            // A write prefix can be a subfolder of the read prefix or separate
            // from it, but it cannot contain it. With the read prefix `docs/`,
            // `docs/notes/` and `stash/notes/` are fine, and `docs/` is not.
            if !read.is_empty() && read.starts_with(write.prefix.as_str()) {
                return Err(format!(
                    "{key} {:?} contains prefix {read:?}; use a subfolder of the prefix, or a prefix separate from it",
                    write.prefix.as_str()
                ));
            }
            if key == "write.trajectory.prefix" {
                for (i, prefetch) in self.prefetch.iter().enumerate() {
                    let folder = self.key_of(&prefetch.from);
                    if folder.starts_with(write.prefix.as_str()) {
                        return Err(format!(
                            "prefetch[{i}].from {:?} is inside {key} {:?}, which the source hides",
                            prefetch.from.as_str(),
                            write.prefix.as_str()
                        ));
                    }
                    // A prefetch of a folder that contains the turns would list
                    // every turn and skip it, so each start would get slower.
                    if write.prefix.starts_with(&folder) {
                        return Err(format!(
                            "prefetch[{i}].from {:?} contains {key} {:?}, so it would list every turn; prefetch a folder that does not contain it",
                            prefetch.from.as_str(),
                            write.prefix.as_str()
                        ));
                    }
                }
            }
        }
        // The two write prefixes cannot overlap. Notes inside the turns prefix
        // would be hidden with the turns, and a notes prefix that contains the
        // turns would list every turn.
        if let (Some(trajectory), Some(notes)) = (&self.write.trajectory, &self.write.notes) {
            let (trajectory, notes) = (trajectory.prefix.as_str(), notes.prefix.as_str());
            if trajectory.starts_with(notes) || notes.starts_with(trajectory) {
                return Err(format!(
                    "write.notes.prefix {notes:?} and write.trajectory.prefix {trajectory:?} overlap; use separate prefixes, such as `stash/notes/` and `stash/turns/`"
                ));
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

    #[test]
    fn a_write_prefix_is_a_subfolder_of_the_prefix_or_separate_from_it() {
        let base =
            "bucket = \"b\"\nregion = \"us-east-1\"\nauth = { sigv4 = {} }\nprefix = \"docs/\"\n";
        let apart = parse(&format!(
            "{base}write.trajectory = {{ prefix = \"stash/turns/\" }}\n"
        ));
        assert_eq!(apart.check(), Ok(()));
        let inside = parse(&format!(
            "{base}write.notes = {{ prefix = \"docs/notes/\" }}\n"
        ));
        assert_eq!(
            inside.check(),
            Ok(()),
            "a folder of its own inside the prefix"
        );
        let same = parse(&format!("{base}write.notes = {{ prefix = \"docs/\" }}\n"));
        let parent = parse(
            "bucket = \"b\"\nregion = \"us-east-1\"\nauth = { sigv4 = {} }\nprefix = \"docs/a/\"\nwrite.notes = { prefix = \"docs/\" }\n",
        );
        for holding in [same, parent] {
            let error = holding.check().unwrap_err();
            assert!(error.starts_with("write.notes.prefix"), "{error}");
            assert!(error.contains("contains prefix"), "{error}");
        }
        let whole = "bucket = \"b\"\nregion = \"us-east-1\"\nauth = { sigv4 = {} }\n";
        let everything = parse(&format!("{whole}write.notes = {{ prefix = \"stash/\" }}\n"));
        assert_eq!(
            everything.check(),
            Ok(()),
            "a source of the whole bucket writes to a folder that it does not show"
        );
        let turns = parse(&format!(
            "{base}write.trajectory = {{ prefix = \"docs/turns/\" }}\nprefetch = [{{ from = \"turns/\", limit = 5 }}]\n"
        ));
        assert!(
            turns
                .check()
                .unwrap_err()
                .contains("which the source hides"),
            "a prefetch of the folder of the turns"
        );
        let top = parse(&format!(
            "{base}write.trajectory = {{ prefix = \"docs/turns/\" }}\nprefetch = [{{ from = \"/\", limit = 5 }}]\n"
        ));
        assert!(
            top.check()
                .unwrap_err()
                .contains("contains write.trajectory.prefix"),
            "a prefetch of the top would list every turn"
        );
        let notes = parse(&format!(
            "{base}write.notes = {{ prefix = \"docs/notes/\" }}\nprefetch = [{{ from = \"notes/\", limit = 5 }}]\n"
        ));
        assert_eq!(
            notes.check(),
            Ok(()),
            "the notes show, so a prefetch can load them"
        );
        let holds_notes = parse(&format!(
            "{base}write.notes = {{ prefix = \"docs/notes/\" }}\nprefetch = [{{ from = \"/\", limit = 5 }}]\n"
        ));
        assert_eq!(
            holds_notes.check(),
            Ok(()),
            "the notes show, so a prefetch can hold them"
        );
        let both = |trajectory: &str, notes: &str| {
            parse(&format!(
                "{base}write.trajectory = {{ prefix = \"{trajectory}\" }}\nwrite.notes = {{ prefix = \"{notes}\" }}\n"
            ))
            .check()
        };
        assert_eq!(both("stash/turns/", "stash/notes/"), Ok(()), "apart");
        for (trajectory, notes) in [
            ("stash/", "stash/"),
            ("stash/turns/", "stash/turns/notes/"),
            ("stash/turns/", "stash/"),
        ] {
            let error = both(trajectory, notes).unwrap_err();
            assert!(error.contains("overlap"), "{trajectory} {notes}: {error}");
        }
    }
}
