use crate::test_support::minimal_config;
use stash_backend::Secret;

use crate::{CliOverrides, ExportAuth, HeaderSecret, TelemetryExport, load_config_str};

fn export(keys: &str) -> String {
    format!("{}\n[telemetry.export]\n{keys}\n", minimal_config(""))
}

fn read(keys: &str) -> Result<Option<TelemetryExport>, String> {
    load_config_str(&export(keys), &CliOverrides::default())
        .map(|config| config.telemetry_export)
        .map_err(|error| error.to_string())
}

#[test]
fn a_config_with_no_export_table_sends_nothing() {
    let config = load_config_str(&minimal_config(""), &CliOverrides::default()).unwrap();

    assert_eq!(config.telemetry_export, None);
}

#[test]
fn an_endpoint_alone_takes_the_default_timeout_and_no_credential() {
    let export = read("endpoint = \"https://collector.example:4318\"").unwrap();

    assert_eq!(
        export,
        Some(TelemetryExport {
            endpoint: "https://collector.example:4318".into(),
            timeout_seconds: 10,
            auth: ExportAuth::Anonymous {},
            metrics: true,
            traces: true,
        })
    );
}

#[test]
fn the_signals_name_what_goes_to_the_collector() {
    let both = read("endpoint = \"https://c.example\"").unwrap().unwrap();
    let traces = read("endpoint = \"https://c.example\"\nsignals = [\"traces\"]")
        .unwrap()
        .unwrap();
    let metrics = read("endpoint = \"https://c.example\"\nsignals = [\"metrics\"]")
        .unwrap()
        .unwrap();

    assert_eq!((both.metrics, both.traces), (true, true));
    assert_eq!((traces.metrics, traces.traces), (false, true));
    assert_eq!((metrics.metrics, metrics.traces), (true, false));
    assert_eq!(both.timeout_seconds, 10);
}

#[test]
fn the_signals_name_at_least_one_signal_each_one_time() {
    for signals in ["[]", "[\"traces\", \"traces\"]"] {
        let error = read(&format!(
            "endpoint = \"https://c.example\"\nsignals = {signals}"
        ))
        .unwrap_err();
        assert!(
            error.contains("telemetry.export.signals must name"),
            "{error}"
        );
    }
}

#[test]
fn a_credential_names_an_environment_variable_or_a_file_never_the_secret() {
    let bearer =
        read("endpoint = \"https://c.example\"\nauth = { bearer = { env = \"OTLP_TOKEN\" } }");
    let header = read(
        "endpoint = \"https://c.example\"\ntimeout_seconds = 30\n\
         auth = { header = { name = \"x-api-key\", env = \"OTLP_KEY\" } }",
    );
    let file = read(
        "endpoint = \"https://c.example\"\n\
         auth = { header = { name = \"x-api-key\", file = \"/run/otlp-key\" } }",
    );
    let literal =
        read("endpoint = \"https://c.example\"\nauth = { bearer = { token = \"s3cret\" } }");
    let both = read(
        "endpoint = \"https://c.example\"\nauth = { bearer = { env = \"T\", file = \"/run/t\" } }",
    );

    let env = |name: &str| Secret::Env(name.to_string().try_into().unwrap());
    assert_eq!(
        bearer.unwrap().unwrap().auth,
        ExportAuth::Bearer(env("OTLP_TOKEN"))
    );
    let header = header.unwrap().unwrap();
    assert_eq!(header.timeout_seconds, 30);
    assert_eq!(
        header.auth,
        ExportAuth::Header(HeaderSecret {
            name: "x-api-key".into(),
            value: env("OTLP_KEY"),
        })
    );
    assert_eq!(
        file.unwrap().unwrap().auth,
        ExportAuth::Header(HeaderSecret {
            name: "x-api-key".into(),
            value: Secret::File("/run/otlp-key".to_string().try_into().unwrap()),
        })
    );
    let error = literal.unwrap_err();
    assert!(error.contains("token"), "{error}");
    assert!(both.unwrap_err().contains("not both"));
}

#[test]
fn a_loopback_collector_may_use_plain_http_and_no_other_may() {
    assert!(read("endpoint = \"http://127.0.0.1:4318\"").is_ok());
    assert!(read("endpoint = \"http://localhost:4318\"").is_ok());
    let plain = read("endpoint = \"http://collector.example\"").unwrap_err();
    for scheme in ["ftp://localhost", "ws://127.0.0.1"] {
        let error = read(&format!("endpoint = \"{scheme}\"")).unwrap_err();
        assert!(
            error.contains("must be https, or http"),
            "{scheme}: {error}"
        );
    }

    assert!(plain.contains("telemetry.export.endpoint"), "{plain}");
    assert!(
        plain.contains("must be https, or http on the loopback"),
        "{plain}"
    );
}

#[test]
fn an_endpoint_that_holds_a_user_a_query_or_a_fragment_is_refused() {
    for endpoint in [
        "https://user:pw@c.example",
        "https://c.example?key=1",
        "https://c.example/#frag",
    ] {
        let error = read(&format!("endpoint = \"{endpoint}\"")).unwrap_err();
        assert!(
            error.contains("must not hold a user, a query, or a fragment"),
            "{error}"
        );
        assert!(
            !error.contains("pw"),
            "the secret is not in the message: {error}"
        );
    }
}

#[test]
fn the_timeout_is_between_one_and_120_seconds() {
    for seconds in [0, 121] {
        let error = read(&format!(
            "endpoint = \"https://c.example\"\ntimeout_seconds = {seconds}"
        ))
        .unwrap_err();
        assert!(
            error.contains("telemetry.export.timeout_seconds must be between 1 and 120"),
            "{error}"
        );
    }
    assert!(read("endpoint = \"https://c.example\"\ntimeout_seconds = 120").is_ok());
}

#[test]
fn the_variable_and_the_header_must_be_usable() {
    let blank = read("endpoint = \"https://c.example\"\nauth = { bearer = { env = \"\" } }");
    assert!(blank.unwrap_err().contains("must not be empty"));
    for auth in [
        "{ bearer = { env = \"A B\" } }",
        "{ header = { name = \"bad name\", env = \"K\" } }",
        "{ header = { name = \"content-type\", env = \"K\" } }",
        "{ header = { name = \"Transfer-Encoding\", env = \"K\" } }",
        "{ header = { name = \"connection\", env = \"K\" } }",
        "{ header = { name = \"te\", env = \"K\" } }",
        "{ header = { name = \"upgrade\", env = \"K\" } }",
        "{ header = { name = \"keep-alive\", env = \"K\" } }",
        "{ header = { name = \"Proxy-Authorization\", env = \"K\" } }",
        "{ header = { name = \"Host\", env = \"K\" } }",
    ] {
        let error = read(&format!("endpoint = \"https://c.example\"\nauth = {auth}")).unwrap_err();
        assert!(error.contains("telemetry.export.auth"), "{auth}: {error}");
    }
}

#[test]
fn an_export_table_without_an_endpoint_or_with_a_stray_key_is_refused() {
    assert!(
        read("timeout_seconds = 5")
            .unwrap_err()
            .contains("missing field `endpoint`")
    );
    let stray = read("endpoint = \"https://c.example\"\nheaders = \"a=b\"").unwrap_err();
    assert!(stray.contains("unknown field `headers`"), "{stray}");
}
