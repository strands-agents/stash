use std::fmt;

use crate::schema::closest;

#[derive(Debug)]
pub enum ConfigError {
    /// The config file could not be opened/read.
    Io {
        path: String,
        source: std::io::Error,
    },
    /// The file was not valid TOML.
    Toml(toml::de::Error),
    /// The TOML parsed but violated the schema. Carries one or more
    /// human-readable validation messages.
    Validation(Vec<String>),
}

impl ConfigError {
    pub fn validation(msg: impl Into<String>) -> Self {
        ConfigError::Validation(vec![msg.into()])
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io { path, source } => {
                write!(f, "could not read config file {path}: {source}")
            }
            ConfigError::Toml(e) => {
                write!(f, "invalid configuration file: {e}")?;
                match hint(e.message()) {
                    Some(hint) => write!(f, "{hint}"),
                    None => Ok(()),
                }
            }
            ConfigError::Validation(errs) => {
                write!(f, "config validation failed:")?;
                for e in errs {
                    write!(f, "\n  - {e}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::Io { source, .. } => Some(source),
            ConfigError::Toml(e) => Some(e),
            ConfigError::Validation(_) => None,
        }
    }
}

impl From<toml::de::Error> for ConfigError {
    fn from(e: toml::de::Error) -> Self {
        ConfigError::Toml(e)
    }
}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// More about a key that serde does not know: why `local` needs no new
/// spelling, or the known key that is closest to it. Serde names the known
/// keys in backticks, as in "unknown field `foldr`, expected one of `folder`".
pub(crate) fn hint(message: &str) -> Option<String> {
    let rest = message
        .strip_prefix("unknown field `")
        .or_else(|| message.strip_prefix("unknown variant `"))?;
    let (unknown, expected) = rest.split_once('`')?;
    if unknown == crate::LOCAL {
        return Some(format!(
            "`{unknown}` takes no config: each mount has the local store, at \
             `local/` in the mount. Remove it."
        ));
    }
    let known = expected.split('`').skip(1).step_by(2);
    closest(unknown, known).map(|known| format!("Did you mean `{known}`?"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_variant_names_the_closest_known_one() {
        assert_eq!(
            hint("unknown variant `gatway`, expected `direct` or `gateway`").as_deref(),
            Some("Did you mean `gateway`?")
        );
    }

    #[test]
    fn validation_constructor_stores_one_message() {
        let error = ConfigError::validation(String::from("mount point is required"));

        match error {
            ConfigError::Validation(messages) => {
                assert_eq!(messages, ["mount point is required"]);
            }
            other => panic!("expected validation error, got {other}"),
        }
    }

    #[test]
    fn validation_display_formats_every_message() {
        let error = ConfigError::Validation(vec![
            "mount point is required".to_string(),
            "at least one source is required".to_string(),
        ]);

        assert_eq!(
            error.to_string(),
            "config validation failed:\n  - mount point is required\n  - at least one source is required"
        );
    }

    #[test]
    fn validation_display_supports_an_empty_message_list() {
        let error = ConfigError::Validation(Vec::new());

        assert_eq!(error.to_string(), "config validation failed:");
    }

    #[test]
    fn validation_errors_have_no_underlying_source() {
        let error = ConfigError::validation("invalid configuration");

        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn io_error_display_includes_the_path_and_source() {
        let error = ConfigError::Io {
            path: "/tmp/config.toml".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied"),
        };

        assert_eq!(
            error.to_string(),
            "could not read config file /tmp/config.toml: access denied"
        );
    }

    #[test]
    fn io_errors_expose_the_underlying_error_as_their_source() {
        let error = ConfigError::Io {
            path: "/tmp/config.toml".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
        };

        let source = std::error::Error::source(&error).expect("I/O errors should have a source");
        let io_error = source
            .downcast_ref::<std::io::Error>()
            .expect("source should remain an I/O error");

        assert_eq!(io_error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(io_error.to_string(), "missing");
    }

    #[test]
    fn toml_errors_convert_without_losing_the_source() {
        let toml_error =
            toml::from_str::<toml::Table>("key = [").expect_err("the TOML is malformed");
        let source_message = toml_error.to_string();

        let error: ConfigError = toml_error.into();

        assert_eq!(
            error.to_string(),
            format!("invalid configuration file: {source_message}")
        );
        let source = std::error::Error::source(&error).expect("TOML errors should have a source");
        assert_eq!(source.to_string(), source_message);
        assert!(source.downcast_ref::<toml::de::Error>().is_some());
    }

    #[test]
    fn result_alias_uses_config_error() {
        fn fail() -> Result<()> {
            Err(ConfigError::validation("invalid configuration"))
        }

        assert!(matches!(fail(), Err(ConfigError::Validation(_))));
    }
}
