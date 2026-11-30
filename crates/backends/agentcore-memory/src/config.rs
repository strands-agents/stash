//! The table of a memory source, for example
//! `[sources.notes]` with `kind = "agentcore-memory"`.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use stash_backend::{
    EndpointAuth, Field, Headers, MetadataFilter, Namespace, NamespaceScope, Predicate, Region,
    endpoint_url,
};

use crate::ops::created_at_filter;

/// The most namespaces that one source shows.
const MAX_NAMESPACES: usize = 5;

/// Why a direct call refuses each `auth` but `sigv4`. No `auth` is `none`.
pub(crate) const DIRECT_NEEDS_SIGV4: &str =
    "the Memory API takes only SigV4; set auth = { sigv4 = {} }";

stash_backend::source_config! {
    /// The keys of a memory source. With no `prefetch`, the mount lists the
    /// records of the last 7 days in each namespace, and an empty list loads
    /// only the profile queries.
    // What `check` refuses, for an editor: `bearer` and `none` need an
    // `endpoint` and take no `region`.
    #[schemars(extend(
        "if" = { "required": ["auth"], "properties": { "auth": { "not": { "required": ["sigv4"] } } } },
        "then" = { "required": ["endpoint"], "properties": { "region": false } }
    ))]
    pub struct MemoryConfig: memory {
        /// The memory's ARN, for example
        /// `arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/notes-abcdefghij`.
        /// The region comes from it.
        #[schemars(title = "Memory ARN")]
        pub arn: MemoryArn,
        /// The URL that each call goes to, for example a VPC endpoint or a
        /// Gateway target,
        /// `https://<id>.gateway.bedrock-agentcore.us-east-1.amazonaws.com/<target>`.
        /// With none, the AWS SDK resolves the endpoint of the region.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Endpoint URL")]
        pub endpoint: Option<String>,
        /// The region that SigV4 signs for, and with no endpoint, the region whose
        /// endpoint the AWS SDK calls. With none, the region that the endpoint's
        /// host names (a loopback host names `us-east-1`), or else the ARN's region.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Region", extend("x-advanced" = true))]
        pub region: Option<Region>,
        /// How each request is authorized: `sigv4` through the AWS SDK, or
        /// `bearer` or `none` (the default, which sends no credential) through
        /// HTTP, which need an endpoint that is not the Memory API.
        #[serde(default, skip_serializing_if = "stash_backend::is_default_auth")]
        #[schemars(
            title = "Auth",
            extend("default" = { "none": {} }, "x-suggested" = "sigv4")
        )]
        pub auth: EndpointAuth,
        /// More headers for each request, by name, each from `env` or `file`,
        /// for example `{ "X-ID-Token" = { file = "/run/id-token" } }`. Only
        /// `bearer` and `none` send them: the AWS SDK sends its own.
        #[serde(default, skip_serializing_if = "Headers::is_empty")]
        #[schemars(title = "Headers", extend("x-advanced" = true))]
        pub headers: Headers,
        /// The namespaces to show, for example `/actor/alice/*`. With none, the
        /// whole memory shows.
        #[serde(default = "whole_memory", skip_serializing_if = "is_whole_memory")]
        #[schemars(title = "Namespaces")]
        pub namespaces: Vec<Namespace>,
    }
}

impl MemoryConfig {
    /// The region of the calls: `region`, or else the region that the endpoint's
    /// host names, or else the ARN's region.
    pub(crate) fn resolved_region(&self) -> Region {
        let named = || Region::of_host(&self.endpoint_host()?);
        self.region
            .clone()
            .or_else(named)
            .unwrap_or_else(|| self.arn.region.clone())
    }

    fn endpoint_host(&self) -> Option<String> {
        let url = endpoint_url(self.endpoint.as_deref()?).ok()?;
        url.host_str().map(str::to_string)
    }

    /// The checks between keys: the endpoint's URL, that a call to the Memory API and a `region` come with SigV4, the
    /// count of namespaces, that no two of them overlap, and that each prefetch
    /// loads from one of them.
    pub(crate) fn check(&self) -> Result<(), String> {
        if let Some(url) = &self.endpoint {
            endpoint_url(url).map_err(|error| format!("endpoint: {error}"))?;
        }
        let sigv4 = matches!(self.auth, EndpointAuth::SigV4(_));
        let direct = self.endpoint_host().is_none_or(|host| is_memory_api(&host));
        if direct && !sigv4 {
            return Err(DIRECT_NEEDS_SIGV4.into());
        }
        if sigv4 && !self.headers.is_empty() {
            return Err(
                "headers go only with bearer or none, which send each call over HTTP; \
                 the AWS SDK of sigv4 sends its own"
                    .into(),
            );
        }
        if self.region.is_some() && !sigv4 {
            return Err(
                "region does nothing without SigV4, which signs for it; remove region, \
                        or set auth = { sigv4 = {} }"
                    .into(),
            );
        }
        if self.namespaces.is_empty() {
            return Err("namespaces must not be empty; omit it to show the whole memory".into());
        }
        if self.namespaces.len() > MAX_NAMESPACES {
            return Err(format!(
                "namespaces holds {}, and a source shows at most {MAX_NAMESPACES}",
                self.namespaces.len()
            ));
        }
        // Each namespace is listed and searched by itself, so one inside another
        // would load its records twice.
        for (i, namespace) in self.namespaces.iter().enumerate() {
            if let Some(other) = self
                .namespaces
                .iter()
                .take(i)
                .find(|other| other.encloses(namespace) || namespace.encloses(other))
            {
                return Err(format!(
                    "namespaces[{i}] {} overlaps {}; each namespace must be apart from the others",
                    **namespace, **other
                ));
            }
        }
        for (i, selector) in self.prefetch.iter().flatten().enumerate() {
            let shown = self
                .namespaces
                .iter()
                .any(|namespace| namespace.encloses(&selector.from));
            if !shown {
                return Err(format!(
                    "prefetch[{i}].from {} is not one of the namespaces, or below one",
                    *selector.from
                ));
            }
        }
        Ok(())
    }
}

/// Whether `host` is the Memory API's own, `bedrock-agentcore.<region>.amazonaws.com`.
fn is_memory_api(host: &str) -> bool {
    let region = host.strip_prefix("bedrock-agentcore.").and_then(|rest| {
        rest.strip_suffix(".amazonaws.com")
            .or_else(|| rest.strip_suffix(".amazonaws.com.cn"))
    });
    region.is_some_and(|region| Region::try_from(region.to_string()).is_ok())
}

fn whole_memory() -> Vec<Namespace> {
    vec![Namespace::from(NamespaceScope::All)]
}

fn is_whole_memory(namespaces: &Vec<Namespace>) -> bool {
    *namespaces == whole_memory()
}

/// An AgentCore Memory ARN, with its region and its memory id.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct MemoryArn {
    arn: String,
    region: Region,
    memory_id: String,
}

impl MemoryArn {
    pub fn as_str(&self) -> &str {
        &self.arn
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn memory_id(&self) -> &str {
        &self.memory_id
    }
}

impl TryFrom<String> for MemoryArn {
    type Error = String;

    fn try_from(arn: String) -> Result<Self, String> {
        let refused = || {
            format!(
                "{arn:?} is not a memory ARN, which looks like \
                 arn:aws:bedrock-agentcore:<region>:<account>:memory/<name>-<10 letters or digits>"
            )
        };
        let mut parts = arn.splitn(6, ':');
        let (
            Some("arn"),
            Some("aws"),
            Some("bedrock-agentcore"),
            Some(region),
            Some(account),
            Some(resource),
        ) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        )
        else {
            return Err(refused());
        };
        let region = Region::try_from(region.to_string()).map_err(|_| refused())?;
        let account_is_valid = !account.is_empty() && account.chars().all(|c| c.is_ascii_digit());
        let memory_id = resource.strip_prefix("memory/").ok_or_else(refused)?;
        if !(account_is_valid && is_memory_id(memory_id)) {
            return Err(refused());
        }
        Ok(MemoryArn {
            region,
            memory_id: memory_id.to_string(),
            arn,
        })
    }
}

/// `<name>-<10 letters or digits>`: the name starts with a letter, and holds at
/// most 100 letters, digits, `-`, and `_`.
fn is_memory_id(id: &str) -> bool {
    let Some((name, suffix)) = id.rsplit_once('-') else {
        return false;
    };
    let name_is_valid = name.len() <= 100
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    name_is_valid && suffix.len() == 10 && suffix.chars().all(|c| c.is_ascii_alphanumeric())
}

impl From<MemoryArn> for String {
    fn from(arn: MemoryArn) -> Self {
        arn.arn
    }
}

impl fmt::Debug for MemoryArn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.arn, f)
    }
}

/// The filter of `predicate` as the service applies it, with a relative time
/// resolved against now.
pub(crate) fn filter(predicate: &Predicate) -> MetadataFilter {
    let Field::CreatedAt = predicate.field;
    created_at_filter(predicate.op, predicate.value.unix_secs())
}

#[cfg(test)]
impl MemoryConfig {
    /// The whole of memory `memory_id`, reached directly, with no prefetch.
    pub(crate) fn direct(memory_id: &str) -> Self {
        MemoryConfig {
            arn: MemoryArn::try_from(format!(
                "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/{memory_id}"
            ))
            .unwrap(),
            endpoint: None,
            region: None,
            auth: EndpointAuth::SigV4(stash_backend::AwsCredentials::default()),
            headers: Headers::default(),
            namespaces: whole_memory(),
            description: String::new(),
            refresh_interval_seconds: None,
            expiry_interval_seconds: None,
            write: stash_backend::MemoryWrite::default(),
            prefetch: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use stash_backend::{FilterOp, When};

    fn read(table: &str) -> Result<MemoryConfig, String> {
        let config: MemoryConfig = toml::from_str(table).map_err(|error| error.to_string())?;
        config.check()?;
        Ok(config)
    }

    const ARN: &str = "arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/notes-abcdefghij";

    /// The `auth` of a call to the Memory API with the default chain of the host.
    const SIGNED: &str = "auth = { sigv4 = {} }";

    #[test]
    fn a_table_with_an_arn_and_sigv4_shows_the_whole_memory_directly() {
        let config = read(&format!("arn = {ARN:?}\n{SIGNED}")).unwrap();
        assert_eq!(config.arn.region(), "us-west-2");
        assert_eq!(config.arn.memory_id(), "notes-abcdefghij");
        assert_eq!(config.endpoint, None);
        assert_eq!(config.region, None);
        assert_eq!(config.auth, EndpointAuth::SigV4(Default::default()));
        assert_eq!(config.namespaces, whole_memory());
        assert_eq!(config.prefetch, None);
        assert_eq!(
            toml::to_string(&config).unwrap().trim(),
            format!("arn = {ARN:?}\n\n[auth.sigv4]"),
            "the defaults are not written back"
        );
    }

    #[test]
    fn a_memory_with_no_auth_sends_no_credential_so_the_memory_api_refuses_it() {
        let config: MemoryConfig = toml::from_str(&format!("arn = {ARN:?}")).unwrap();
        assert_eq!(config.auth, EndpointAuth::Anonymous {});

        let error = config.check().unwrap_err();
        assert!(
            error.contains("auth = { sigv4 = {} }"),
            "the error names the fix: {error}"
        );
    }

    #[test]
    fn each_key_reads_into_its_type() {
        let config = read(&format!(
            r#"
arn = {ARN:?}
write.trajectory.actor = "alice"
namespaces = ["/actor/alice/*", "/team"]
endpoint = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp/stashmem"
region = "us-east-1"
auth = {{ sigv4 = {{ profile = "team" }} }}

[[prefetch]]
from = "/actor/alice/facts/*"
query = "deployment patterns"
limit = 5
where = [{{ field = "createdAt", op = "gte", value = "2026-01-02T03:04:05Z" }}]
"#
        ))
        .unwrap();

        let actor = config
            .write
            .trajectory
            .as_ref()
            .map(|trajectory| &*trajectory.actor);
        assert_eq!(actor, Some("alice"));
        assert_eq!(
            config
                .namespaces
                .iter()
                .map(|namespace| namespace.to_string())
                .collect::<Vec<_>>(),
            ["/actor/alice/*", "/team"]
        );
        assert_eq!(
            config.endpoint.as_deref(),
            Some("https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp/stashmem")
        );
        assert_eq!(config.region.as_deref(), Some("us-east-1"));
        assert!(
            matches!(&config.auth, EndpointAuth::SigV4(aws) if aws.profile.as_deref() == Some("team"))
        );
        let selector = &config.prefetch.as_ref().unwrap()[0];
        assert_eq!(selector.limit, NonZeroUsize::new(5));
        assert_eq!(
            filter(&selector.filters[0]),
            created_at_filter(FilterOp::GreaterThanOrEquals, 1_767_323_045)
        );

        let written = toml::to_string(&config).unwrap();
        assert_eq!(
            read(&written).unwrap(),
            config,
            "the table reads back the same"
        );
    }

    #[test]
    fn a_relative_time_is_resolved_when_the_filter_is_made() {
        let when = When::try_from("now-30d".to_string()).unwrap();
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        assert!((when.unix_secs() - (now - 30 * 86_400)).abs() <= 60);
        assert_eq!(
            String::from(when),
            "now-30d",
            "it is written back as it was read"
        );

        for refused in ["now-0d", "now-7w", "now-xd", "yesterday"] {
            assert!(When::try_from(refused.to_string()).is_err(), "{refused}");
        }
    }

    #[test]
    fn each_op_reaches_the_memory_as_its_created_at_filter() {
        for (op, expected) in [
            ("gt", FilterOp::GreaterThan),
            ("gte", FilterOp::GreaterThanOrEquals),
            ("lt", FilterOp::LessThan),
            ("lte", FilterOp::LessThanOrEquals),
            ("eq", FilterOp::Equals),
        ] {
            let config = read(&format!(
                "arn = {ARN:?}\n{SIGNED}\n[[prefetch]]\nfrom = \"/*\"\n\
                 where = [{{ field = \"createdAt\", op = \"{op}\", value = \"2026-01-02T03:04:05Z\" }}]"
            ))
            .unwrap();
            let selector = &config.prefetch.unwrap()[0];
            assert_eq!(
                filter(&selector.filters[0]),
                created_at_filter(expected, 1_767_323_045),
                "{op}"
            );
        }
    }

    #[test]
    fn a_memory_arn_names_the_memory_service_a_region_an_account_and_a_memory_id() {
        let arn = |id: &str| {
            MemoryArn::try_from(format!("arn:aws:bedrock-agentcore:us-east-1:1:memory/{id}"))
        };
        assert!(arn("a-abcdefghij").is_ok());
        assert!(arn(&format!("{}-abcdefghij", "a".repeat(100))).is_ok());
        assert!(arn("team-memory_1-abcdefghij").is_ok());
        for id in [
            format!("{}-abcdefghij", "a".repeat(101)),
            "1name-abcdefghij".into(),
            "name-abcdefghi".into(),
            "name-abcdefghijk".into(),
            "name.with.dot-abcdefghij".into(),
            "name-abcdefghij/extra".into(),
            "abcdefghij".into(),
        ] {
            assert!(arn(&id).is_err(), "memory id {id:?}");
        }
        for refused in [
            "arn:aws-us-gov:bedrock-agentcore:us-east-1:123:memory/name-abcdefghij",
            "arn:aws:bedrock:us-east-1:123:memory/name-abcdefghij",
            "arn:aws:bedrock-agentcore:US-EAST-1:123:memory/name-abcdefghij",
            "arn:aws:bedrock-agentcore::123:memory/name-abcdefghij",
            "arn:aws:bedrock-agentcore:us-east-1:account:memory/name-abcdefghij",
            "arn:aws:bedrock-agentcore:us-east-1::memory/name-abcdefghij",
            "arn:aws:bedrock-agentcore:us-east-1:123:connection/name-abcdefghij",
        ] {
            assert!(
                MemoryArn::try_from(refused.to_string()).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_its_type_is_refused() {
        for (table, wrong) in [
            (
                "arn = \"arn:aws:s3:::bucket\"".to_string(),
                "not a memory ARN",
            ),
            (
                format!("arn = {ARN:?}\n{SIGNED}\nnamespaces = [\"/a*b\"]"),
                "'*'",
            ),
            (
                format!("arn = {ARN:?}\nwrite.trajectory.actor = \" \""),
                "must not be empty",
            ),
            (
                format!("arn = {ARN:?}\nactor = \"alice\""),
                "unknown field `actor`",
            ),
            (
                format!("arn = {ARN:?}\n[[prefetch]]\nfrom = \"/*\"\nlimit = 0"),
                "nonzero",
            ),
            (format!("arn = {ARN:?}\narnn = 1"), "unknown field"),
            (
                format!("arn = {ARN:?}\nregion = \"US-EAST-1\""),
                "is not a region",
            ),
        ] {
            let error = read(&table).unwrap_err();
            assert!(error.contains(wrong), "{table}: {error}");
        }
    }

    #[test]
    fn each_write_key_works_without_the_other() {
        let keys = |keys: &str| read(&format!("arn = {ARN:?}\nauth = {{ sigv4 = {{}} }}\n{keys}"));

        for written in [
            "write.trajectory.actor = \"alice\"",
            "write.notes.namespace = \"/notes/alice/\"",
            "write.trajectory.actor = \"alice\"\nwrite.notes.namespace = \"/notes/alice/\"",
        ] {
            assert!(keys(written).is_ok(), "{written}");
        }
        let bad = keys("write.notes.namespace = \"/notes/*\"").unwrap_err();
        assert!(bad.contains("is not a notes namespace"), "{bad}");
    }

    #[test]
    fn an_endpoint_must_parse_and_be_https_unless_its_host_is_loopback() {
        let endpoint = |url: &str| read(&format!("arn = {ARN:?}\nendpoint = {url:?}"));
        for url in ["http://vpce.example.com", "not a url"] {
            let error = endpoint(url).unwrap_err();
            assert!(error.starts_with("endpoint: "), "{url}: {error}");
        }
        for url in ["https://vpce.example.com", "http://127.0.0.1:8080/t"] {
            assert!(endpoint(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn the_region_is_the_region_key_or_the_endpoints_host_or_else_the_arns() {
        let region = |keys: &str| {
            read(&format!("arn = {ARN:?}\n{SIGNED}\n{keys}"))
                .unwrap()
                .resolved_region()
                .to_string()
        };
        // ARN is in us-west-2.
        assert_eq!(region(""), "us-west-2");
        assert_eq!(
            region(
                r#"endpoint = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/t""#
            ),
            "us-east-1"
        );
        assert_eq!(
            region(r#"endpoint = "https://bedrock-agentcore.ap-south-1.amazonaws.com""#),
            "ap-south-1"
        );
        assert_eq!(
            region(r#"endpoint = "https://gw.example.com/t""#),
            "us-west-2"
        );
        assert_eq!(
            region(
                "endpoint = \"https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/t\"\n\
                 region = \"eu-west-1\""
            ),
            "eu-west-1"
        );
        assert_eq!(region(r#"region = "eu-west-1""#), "eu-west-1");
    }

    #[test]
    fn bearer_and_none_need_an_endpoint_that_is_not_the_memory_api_and_take_no_region() {
        let memory_api = "endpoint = \"https://bedrock-agentcore.us-west-2.amazonaws.com\"";
        let gateway = "endpoint = \"https://gw.example.com/t\"";
        for auth in [
            "auth = { bearer = { env = \"TOKEN\" } }",
            "auth = { none = {} }",
        ] {
            for direct in ["", memory_api] {
                let error = read(&format!("arn = {ARN:?}\n{auth}\n{direct}")).unwrap_err();
                assert!(error.contains("sigv4 = {}"), "{auth} {direct}: {error}");
            }
            assert!(
                read(&format!("arn = {ARN:?}\n{auth}\n{gateway}")).is_ok(),
                "{auth}"
            );
            let with_region = format!("arn = {ARN:?}\n{auth}\n{gateway}\nregion = \"us-east-1\"");
            let error = read(&with_region).unwrap_err();
            assert!(
                error.contains("region does nothing without SigV4"),
                "{auth}: {error}"
            );
        }
        assert!(
            read(&format!("arn = {ARN:?}\n{SIGNED}\n{memory_api}")).is_ok(),
            "SigV4 to the Memory API"
        );
    }

    #[test]
    fn headers_go_only_with_a_call_over_http_and_not_through_the_aws_sdk() {
        let headers = "headers = { X-ID-Token = { file = \"/run/id\" } }";
        let gateway = "endpoint = \"https://gw.example.com/t\"";

        let signed = read(&format!("arn = {ARN:?}\n{SIGNED}\n{gateway}\n{headers}")).unwrap_err();
        assert!(
            signed.contains("headers go only with bearer or none"),
            "{signed}"
        );
        let bearer = format!("arn = {ARN:?}\n{gateway}\nauth = {{ none = {{}} }}\n{headers}");
        assert!(read(&bearer).is_ok(), "a call over HTTP sends them");
    }

    #[test]
    fn a_prefetch_outside_the_namespaces_and_too_many_or_overlapping_namespaces_are_refused() {
        let outside = read(&format!(
            "arn = {ARN:?}\n{SIGNED}\nnamespaces = [\"/team/*\"]\n[[prefetch]]\nfrom = \"/actor/alice/*\""
        ))
        .unwrap_err();
        assert!(outside.contains("prefetch[0].from"), "{outside}");

        let six = (0..6).map(|i| format!("\"/n{i}\"")).collect::<Vec<_>>();
        let five = read(&format!(
            "arn = {ARN:?}\n{SIGNED}\nnamespaces = [{}]",
            six[..5].join(", ")
        ));
        assert_eq!(
            five.unwrap().namespaces.len(),
            5,
            "five namespaces are allowed"
        );
        let crowded = read(&format!(
            "arn = {ARN:?}\n{SIGNED}\nnamespaces = [{}]",
            six.join(", ")
        ));
        assert!(crowded.unwrap_err().contains("at most 5"));

        let empty = read(&format!("arn = {ARN:?}\n{SIGNED}\nnamespaces = []")).unwrap_err();
        assert!(empty.contains("must not be empty"), "{empty}");

        for overlapping in [
            r#"["/actor/alice/*", "/actor/alice/facts/*"]"#,
            r#"["/actor/alice/facts/*", "/actor/alice/*"]"#,
            r#"["/team", "/team"]"#,
        ] {
            let error = read(&format!(
                "arn = {ARN:?}\n{SIGNED}\nnamespaces = {overlapping}"
            ))
            .unwrap_err();
            assert!(error.contains("overlaps"), "{overlapping}: {error}");
        }
    }
}
