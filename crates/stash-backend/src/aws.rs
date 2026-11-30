use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use aws_config::Region;
use aws_config::profile::ProfileFileCredentialsProvider;
use aws_config::provider_config::ProviderConfig;
use aws_config::{AppName, BehaviorVersion, SdkConfig};
use aws_credential_types::Credentials;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider, future};
use tokio::sync::Mutex;

/// How long before its expiry a held credential is resolved again.
const REFRESH_BEFORE: Duration = Duration::from_secs(5 * 60);

/// One AWS credential source, with the SDK config of each region it is used in.
pub struct AwsConnection {
    /// The named profile, or `None` for the default credential chain.
    profile: Option<String>,
    by_region: Mutex<BTreeMap<String, SdkConfig>>,
}

impl AwsConnection {
    pub fn new(profile: Option<String>) -> Self {
        AwsConnection {
            profile,
            by_region: Mutex::new(BTreeMap::new()),
        }
    }

    /// The SDK config of `region`. A named profile signs with that profile
    /// only, never with environment keys or instance metadata. With no
    /// profile, the default chain of the host signs.
    pub async fn sdk_config(&self, region: &str) -> SdkConfig {
        let mut by_region = self.by_region.lock().await;
        if let Some(config) = by_region.get(region) {
            return config.clone();
        }

        let region = Region::new(region.to_string());
        let mut loader = aws_config::defaults(BehaviorVersion::latest()).region(region.clone());
        if let Some(profile) = &self.profile {
            let only_the_profile = ProfileFileCredentialsProvider::builder()
                .configure(&ProviderConfig::default().with_region(Some(region.clone())))
                .profile_name(profile)
                .build();
            loader = loader
                .profile_name(profile)
                .credentials_provider(only_the_profile);
        }

        if let Ok(name) = AppName::new(format!("stash-{}", env!("CARGO_PKG_VERSION"))) {
            loader = loader.app_name(name);
        }
        let config = loader.load().await;
        let config = match config.credentials_provider() {
            Some(provider) => config
                .to_builder()
                .credentials_provider(SharedCredentialsProvider::new(Held::new(provider)))
                .build(),
            None => config,
        };
        by_region.insert(region.to_string(), config.clone());
        config
    }
}

/// A credentials provider that resolves its credential once, and again only
/// when the credential is near its expiry. A `credential_process` profile
/// then starts its process once for each credential, not once for each
/// request. If a refresh fails, it keeps a credential that has not expired.
#[derive(Debug)]
struct Held {
    inner: SharedCredentialsProvider,
    held: Mutex<Option<Credentials>>,
}

impl Held {
    fn new(inner: SharedCredentialsProvider) -> Self {
        Held {
            inner,
            held: Mutex::new(None),
        }
    }

    async fn credentials(&self) -> aws_credential_types::provider::Result {
        let mut held = self.held.lock().await;
        let now = SystemTime::now();
        if let Some(credentials) = held
            .as_ref()
            .filter(|c| expires_after(c, now + REFRESH_BEFORE))
        {
            return Ok(credentials.clone());
        }
        match self.inner.provide_credentials().await {
            Ok(credentials) => {
                *held = Some(credentials.clone());
                Ok(credentials)
            }
            Err(error) => match held.as_ref().filter(|c| expires_after(c, now)) {
                Some(credentials) => Ok(credentials.clone()),
                None => Err(error),
            },
        }
    }
}

/// A credential with no expiry is valid at each `at`.
fn expires_after(credentials: &Credentials, at: SystemTime) -> bool {
    credentials.expiry().is_none_or(|expiry| expiry > at)
}

impl ProvideCredentials for Held {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(self.credentials())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use aws_credential_types::provider::error::CredentialsError;

    use super::*;

    #[tokio::test]
    async fn one_region_is_configured_once_and_reused() {
        let conn = AwsConnection::new(None);

        let first = conn.sdk_config("us-east-1").await;
        let second = conn.sdk_config("us-east-1").await;

        assert_eq!(conn.by_region.lock().await.len(), 1);
        assert_eq!(
            first.region().map(Region::to_string),
            second.region().map(Region::to_string)
        );
    }

    #[tokio::test]
    async fn the_sdk_config_names_stash_as_the_app() {
        let config = AwsConnection::new(None).sdk_config("us-east-1").await;

        assert_eq!(
            config.app_name().map(|name| name.as_ref().to_string()),
            Some(format!("stash-{}", env!("CARGO_PKG_VERSION")))
        );
    }

    #[tokio::test]
    async fn each_region_gets_its_own_config() {
        let conn = AwsConnection::new(None);

        let east = conn.sdk_config("us-east-1").await;
        let west = conn.sdk_config("us-west-2").await;

        assert_eq!(
            east.region().map(|r| r.to_string()).as_deref(),
            Some("us-east-1")
        );
        assert_eq!(
            west.region().map(|r| r.to_string()).as_deref(),
            Some("us-west-2")
        );
        assert_eq!(conn.by_region.lock().await.len(), 2);
    }

    /// The child of `a_named_profile_signs_with_its_own_keys_and_never_with_environment_keys`:
    /// it prints the access key that profile `team` gives at its third request.
    #[tokio::test]
    #[ignore = "run by a_named_profile_signs_with_its_own_keys_and_never_with_environment_keys, in a process with environment keys"]
    async fn print_the_access_key_that_profile_team_signs_with() {
        let config = AwsConnection::new(Some("team".to_string()))
            .sdk_config("us-east-1")
            .await;
        let provider = config.credentials_provider().unwrap();
        for _ in 0..2 {
            let _ = provider.provide_credentials().await;
        }
        let line = match provider.provide_credentials().await {
            Ok(credentials) => format!("key={}", credentials.access_key_id()),
            Err(error) => format!("error={error:?}"),
        };
        use std::io::Write;
        writeln!(std::io::stdout(), "{line}").unwrap();
    }

    /// Runs the child test in a process whose environment has `env`, and
    /// returns what it printed.
    fn child_with(env: &[(&str, &std::path::Path)]) -> String {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "aws::tests::print_the_access_key_that_profile_team_signs_with",
                "--ignored",
                "--nocapture",
            ])
            .env("AWS_ACCESS_KEY_ID", "ENVIRONMENT-KEY")
            .env("AWS_SECRET_ACCESS_KEY", "environment-secret")
            .env_remove("AWS_PROFILE");
        for (name, value) in env {
            child.env(name, value);
        }
        String::from_utf8_lossy(&child.output().unwrap().stdout).to_string()
    }

    #[test]
    fn a_named_profile_signs_with_its_own_keys_and_never_with_environment_keys() {
        let dir = std::env::temp_dir().join(format!("stash-profile-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let credentials = dir.join("credentials");
        let config = dir.join("config");
        std::fs::write(
            &credentials,
            "[team]\naws_access_key_id = PROFILE-KEY\naws_secret_access_key = profile-secret\n",
        )
        .unwrap();
        std::fs::write(&config, "").unwrap();
        let files = [
            ("AWS_SHARED_CREDENTIALS_FILE", credentials.as_path()),
            ("AWS_CONFIG_FILE", config.as_path()),
        ];

        let named = child_with(&files);
        std::fs::write(&credentials, "[other]\naws_access_key_id = OTHER\n").unwrap();
        let missing = child_with(&files);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(named.contains("key=PROFILE-KEY"), "{named}");
        assert!(
            missing.contains("error=")
                && missing.contains("team")
                && !missing.contains("ENVIRONMENT-KEY"),
            "a missing profile never falls back to the environment: {missing}"
        );
    }

    #[test]
    fn a_credential_process_profile_runs_its_process_once_for_three_requests() {
        let dir = std::env::temp_dir().join(format!("stash-process-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let runs = dir.join("runs");
        let script = dir.join("process.sh");
        std::fs::write(
            &script,
            format!(
                "echo run >> {}\n\
                 echo '{{\"Version\":1,\"AccessKeyId\":\"PROCESS-KEY\",\"SecretAccessKey\":\"s\",\
                 \"SessionToken\":\"t\",\"Expiration\":\"2099-01-01T00:00:00Z\"}}'\n",
                runs.display()
            ),
        )
        .unwrap();
        let config = dir.join("config");
        std::fs::write(
            &config,
            format!(
                "[profile team]\ncredential_process = sh {}\n",
                script.display()
            ),
        )
        .unwrap();
        let credentials = dir.join("credentials");
        std::fs::write(&credentials, "").unwrap();

        let printed = child_with(&[
            ("AWS_SHARED_CREDENTIALS_FILE", credentials.as_path()),
            ("AWS_CONFIG_FILE", config.as_path()),
        ]);
        let count = std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(printed.contains("key=PROCESS-KEY"), "{printed}");
        assert_eq!(count, 1, "the held credential serves each later request");
    }

    /// A provider that counts its calls, and gives a credential that expires
    /// `lifetime` after each call.
    #[derive(Debug)]
    struct Counting {
        calls: Arc<AtomicUsize>,
        lifetime: Duration,
        fails: bool,
    }

    impl ProvideCredentials for Counting {
        fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
        where
            Self: 'a,
        {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fails && call > 0 {
                return future::ProvideCredentials::ready(Err(CredentialsError::not_loaded(
                    "down",
                )));
            }
            let expiry = SystemTime::now() + self.lifetime;
            future::ProvideCredentials::ready(Ok(Credentials::new(
                format!("key-{call}"),
                "secret",
                None,
                Some(expiry),
                "test",
            )))
        }
    }

    fn held(lifetime: Duration, fails: bool) -> (Held, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Counting {
            calls: Arc::clone(&calls),
            lifetime,
            fails,
        };
        (Held::new(SharedCredentialsProvider::new(inner)), calls)
    }

    #[tokio::test]
    async fn a_held_credential_is_resolved_once_until_it_is_near_its_expiry() {
        let (lasting, calls) = held(Duration::from_secs(3600), false);
        for _ in 0..5 {
            lasting.provide_credentials().await.unwrap();
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a valid credential is held"
        );

        let (expiring, calls) = held(REFRESH_BEFORE / 2, false);
        let first = expiring.provide_credentials().await.unwrap();
        let second = expiring.provide_credentials().await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a credential near its expiry is resolved again"
        );
        assert_ne!(first.access_key_id(), second.access_key_id());
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_a_credential_that_has_not_expired() {
        let (failing, _) = held(REFRESH_BEFORE / 2, true);
        let first = failing.provide_credentials().await.unwrap();

        let kept = failing.provide_credentials().await.unwrap();

        assert_eq!(kept.access_key_id(), first.access_key_id());

        let (expired, _) = held(Duration::ZERO, true);
        expired.provide_credentials().await.unwrap();
        assert!(
            expired.provide_credentials().await.is_err(),
            "a failed refresh never gives a credential that has expired"
        );
    }
}
