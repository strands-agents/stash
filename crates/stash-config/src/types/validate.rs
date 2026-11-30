//! What a config must satisfy, checked all at once.
//!
//! [`problems`] is every reason a config would not build — not just the first
//! — each naming the dotted path at fault. Serde has already read each value
//! into its type; the checks here are what a type cannot say: a range, a mount
//! point, the endpoint of a collector, and the rules that read several values
//! (no harness twice). Each kind checks its own
//! rules between keys ([`AnySourceConfig::check`]).
//!
//! Every check takes `at`, the path of the value it checks, and names it at the
//! start of its message.

use std::path::Path;
use std::time::{Duration, Instant};

use stash_backend::Secret;
use stash_path::PathSegment;

use crate::parse::Document;
use crate::sources::{KeyError, UncheckedSource};
use crate::{ConfigError, ExportAuth, ExportBlock, defaults};

/// A check's outcome: `Err` is the message, naming the path at fault.
pub type Checked = std::result::Result<(), String>;

/// The problem of the mount point that the file holds, if it has one.
pub(crate) fn mount_point_problem(document: &Document) -> Option<String> {
    match document.mount_point.as_deref() {
        None => Some("Required field missing: mount_point".into()),
        Some(path) => check_mount_point(path, "mount_point").err(),
    }
}

/// Every problem of `document` but its mount point, in document order, with
/// `sources` as serde read them.
pub(crate) fn problems(document: &Document, sources: &[UncheckedSource]) -> Vec<String> {
    let mut checks: Vec<Checked> = Vec::new();
    for source in sources {
        let at = source.at();
        checks.push(check_mount_name(&source.name, &at).map(drop));
        checks.push(optional(source.config.refresh_interval_seconds(), |n| {
            check_interval(n, &format!("{at}.refresh_interval_seconds"))
        }));
        checks.push(optional(source.config.expiry_interval_seconds(), |n| {
            check_interval(n, &format!("{at}.expiry_interval_seconds"))
        }));
        checks.push(
            source
                .config
                .check()
                .map_err(|error| KeyError::table(error).at(&at)),
        );
    }

    checks.push(optional(document.refresh_interval_seconds, |n| {
        check_interval(n, "refresh_interval_seconds")
    }));
    checks.push(optional(document.expiry_interval_seconds, |n| {
        check_interval(n, "expiry_interval_seconds")
    }));
    checks.push(optional(document.cache_max_bytes, check_cache_max_bytes));
    if let Some(export) = &document.telemetry.export {
        checks.extend(check_export(export));
    }

    if sources.len() > crate::MAX_SOURCES {
        checks.push(Err(format!(
            "sources must contain at most {} sources, got {}",
            crate::MAX_SOURCES,
            sources.len()
        )));
    }
    checks.extend(rules(document, sources));

    checks
        .into_iter()
        .filter_map(std::result::Result::err)
        .collect()
}

/// The checks that read more than one value.
fn rules(document: &Document, sources: &[UncheckedSource]) -> Vec<Checked> {
    let mut checks = Vec::new();

    // A source named `local` would have the local store's `_sources` page.
    for source in sources.iter().filter(|s| s.name == crate::LOCAL) {
        checks.push(Err(format!(
            "{} has the name of the local store; give the source another name",
            source.at()
        )));
    }

    checks.extend(crate::types::harness::repeated(&document.harnesses).map(Err));
    checks
}

fn optional<T>(value: Option<T>, check: impl FnOnce(T) -> Checked) -> Checked {
    value.map_or(Ok(()), check)
}

pub(crate) fn message_of(error: ConfigError) -> String {
    match error {
        ConfigError::Validation(messages) => messages.join("; "),
        other => other.to_string(),
    }
}

// --- one value ------------------------------------------------------------------

pub(crate) fn check_mount_point(path: &str, at: &str) -> Checked {
    if !is_absolute(path) || path.contains('~') {
        return Err(format!(
            "{at} must be an absolute path with no ~ in it; Stash does not expand ~ or \
             resolve a relative path, so give an absolute path, got: {path}"
        ));
    }
    Ok(())
}

/// An interval is refused when the monotonic clock of this platform cannot add
/// it to now.
pub(crate) fn check_interval(n: u64, at: &str) -> Checked {
    if Instant::now().checked_add(Duration::from_secs(n)).is_none() {
        return Err(format!(
            "{at} is too large for this platform's monotonic clock: {n}"
        ));
    }
    Ok(())
}

fn check_cache_max_bytes(n: u64) -> Checked {
    if n < defaults::CACHE_MAX_BYTES_MIN {
        return Err(format!(
            "cache_max_bytes must be at least {} (10 MB), got {n}",
            defaults::CACHE_MAX_BYTES_MIN
        ));
    }
    Ok(())
}

/// Every problem of `[telemetry.export]`.
fn check_export(export: &ExportBlock) -> Vec<Checked> {
    const AT: &str = "telemetry.export";
    let mut checks = vec![check_export_endpoint(
        &export.endpoint,
        &format!("{AT}.endpoint"),
    )];
    if let Some(seconds) = export.timeout_seconds {
        checks.push(
            if (1..=defaults::TELEMETRY_TIMEOUT_SECONDS_MAX).contains(&seconds) {
                Ok(())
            } else {
                Err(format!(
                    "{AT}.timeout_seconds must be between 1 and {}, got {seconds}",
                    defaults::TELEMETRY_TIMEOUT_SECONDS_MAX
                ))
            },
        );
    }
    let variable = |secret: &Secret, at: String| match secret {
        Secret::Env(env) => {
            let valid = env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            valid
                .then_some(())
                .ok_or_else(|| format!("{at} must name an environment variable, got {env:?}"))
        }
        Secret::File(_) => Ok(()),
    };
    if let Some(signals) = &export.signals {
        let distinct: std::collections::HashSet<_> = signals.iter().collect();
        if signals.is_empty() || distinct.len() != signals.len() {
            checks.push(Err(format!(
                "{AT}.signals must name each signal one time, and at least one"
            )));
        }
    }
    match &export.auth {
        ExportAuth::Anonymous {} => {}
        ExportAuth::Bearer(secret) => {
            checks.push(variable(secret, format!("{AT}.auth.bearer.env")));
        }
        ExportAuth::Header(header) => {
            checks.push(
                stash_backend::check_header_name(&header.name)
                    .map_err(|error| format!("{AT}.auth.header.name {error}")),
            );
            checks.push(variable(&header.value, format!("{AT}.auth.header.env")));
        }
    }
    checks
}

/// A collector gets a credential, so its endpoint follows the rule of a source
/// ([`stash_backend::may_carry_credential`]). It also holds no user, query,
/// or fragment, which would end up in the request line or in a log. That check
/// comes first, so that the message never shows a password.
fn check_export_endpoint(endpoint: &str, at: &str) -> Checked {
    let url = url::Url::parse(endpoint)
        .map_err(|error| format!("{at}: the endpoint is not a URL: {error}"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "{at}: the endpoint must not hold a user, a query, or a fragment"
        ));
    }
    if !stash_backend::may_carry_credential(&url) {
        return Err(format!(
            "{at}: the endpoint must be https, or http on the loopback"
        ));
    }
    Ok(())
}

/// A source's `name` becomes a mount-tree directory, a CLI argument, and a token
/// in a shell-executed harness hook command, so beyond being a path segment it
/// is confined to a conservative identifier charset — ASCII letters, digits,
/// `-`, `_`, `.` — which rules out whitespace and shell metacharacters. Kept in
/// step with `stash_daemon::configuration::validate_name`, which guards the
/// mount name given to `create`. (Record filenames deeper in the tree stay
/// permissive.) Returns the name as its folder.
pub(crate) fn check_mount_name(name: &str, at: &str) -> std::result::Result<PathSegment, String> {
    let segment = PathSegment::new(name)
        .map_err(|error| format!("{at} is not a valid mount name: {error}"))?;
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "{at} {name:?} must use only letters, digits, '-', '_', '.' (no spaces or shell \
             metacharacters)"
        ));
    }
    Ok(segment)
}

/// True if `p` is an absolute POSIX path (mount points are always POSIX here).
pub(crate) fn is_absolute(p: &str) -> bool {
    Path::new(p).is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{minimal_config, validation_message};

    #[test]
    fn an_interval_rejects_values_that_cannot_be_added_to_an_instant() {
        assert_eq!(check_interval(0, "root.ttl"), Ok(()));
        assert_eq!(check_interval(300, "root.ttl"), Ok(()));
        assert_eq!(
            check_interval(u64::MAX, "root.ttl"),
            Err(format!(
                "root.ttl is too large for this platform's monotonic clock: {}",
                u64::MAX
            ))
        );
    }

    fn load_at(mount_point: &str) -> crate::Result<crate::MountConfig> {
        let document = minimal_config("").replace("/tmp/stash", mount_point);
        crate::load_config_str(&document, &Default::default())
    }

    #[test]
    fn a_mount_point_with_a_tilde_anywhere_is_refused_with_a_message_that_names_the_tilde() {
        for mount_point in ["/a/b/~/c", "/a/b/~c", "/a/notes~"] {
            assert_eq!(
                validation_message(load_at(mount_point).unwrap_err()),
                format!(
                    "mount_point must be an absolute path with no ~ in it; Stash \
                     does not expand ~ or resolve a relative path, so give an absolute path, \
                     got: {mount_point}"
                )
            );
        }
    }

    #[test]
    fn an_absolute_mount_point_with_no_tilde_still_loads() {
        let config = load_at("/a/b/c").unwrap();
        assert_eq!(config.mount_point, Path::new("/a/b/c"));
    }
}
