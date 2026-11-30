//! Environment-token tests run in one test to avoid concurrent environment access.
#![expect(unsafe_code, reason = "set_var/remove_var; see the module doc")]

use reqwest::header::{AUTHORIZATION, HeaderValue};
use stash_backend::{Auth, BackendError, Result, Secret};

/// SAFETY: this is the only test in this binary, so no other thread is reading
/// the environment while it is written.
fn set(name: &str, value: &str) {
    // SAFETY: the only test in this binary; see the module doc.
    unsafe { std::env::set_var(name, value) };
}

fn unset(name: &str) {
    // SAFETY: the only test in this binary; see the module doc.
    unsafe { std::env::remove_var(name) };
}

async fn authorization(auth: &Auth) -> Result<HeaderValue> {
    let mut request = reqwest::Client::new()
        .post("https://gateway.example.invalid/mcp")
        .build()?;
    auth.sign(&mut request).await?;
    request
        .headers()
        .get(AUTHORIZATION)
        .cloned()
        .ok_or_else(|| BackendError::other().with_code("no authorization header"))
}

#[tokio::test]
async fn a_variable_is_read_on_every_call_and_never_logged() {
    const NAME: &str = "STASH_TEST_GATEWAY_TOKEN";
    let auth = Auth::Bearer(Secret::Env(NAME.to_string().try_into().unwrap()));

    set(NAME, "ey-first");
    let first = authorization(&auth).await.unwrap();
    assert_eq!(first, "Bearer ey-first");
    assert!(
        first.is_sensitive(),
        "the token is hidden from Debug output"
    );

    // Read on each call: the daemon's own environment is the one source of
    // the value, and the client does not keep a copy.
    set(NAME, "ey-second");
    assert_eq!(
        authorization(&auth).await.unwrap(),
        "Bearer ey-second",
        "the value is not captured at construction"
    );

    // Empty values are invalid credentials.
    set(NAME, "   ");
    let blank = authorization(&auth)
        .await
        .expect_err("a blank value is no token");
    assert!(
        blank.code.as_deref().unwrap().contains("is empty"),
        "{blank}"
    );

    // Missing-variable errors include the variable name.
    unset(NAME);
    let absent = authorization(&auth)
        .await
        .expect_err("an unset variable fails");
    assert!(absent.code.as_deref().unwrap().contains(NAME), "{absent}");
    assert!(absent.is_transient(), "the variable may yet be exported");
}
