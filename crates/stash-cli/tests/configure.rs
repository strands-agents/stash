//! The questions of `stash configure`, answered through a pseudo-terminal, and
//! its refusal when it has no terminal to ask them on.

mod binary;
mod common;
mod pty;

use std::io;
use std::os::unix::fs::PermissionsExt;

use common::{run_local, scratch_dir};

/// The wizard reads keys in raw mode, so it refuses a run whose stdin or stdout
/// is not a terminal. It must refuse before it writes anything: a caller that
/// pipes the command, such as a script or another agent, would otherwise get a
/// half-written config file.
#[test]
fn configure_without_a_terminal_exits_1_and_writes_no_config() -> io::Result<()> {
    let root = new_scratch()?;
    let config = root.join("stash.toml");

    let (code, text) = run_local(
        &root,
        &["configure", "--config", &config.display().to_string()],
    )?;

    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("requires a terminal"),
        "the refusal should say that configure needs a terminal, got:\n{text}"
    );
    assert!(
        !config.exists(),
        "configure wrote {} before it refused",
        config.display()
    );
    std::fs::remove_dir_all(root)
}

/// Answering every question of a new config writes a file that `create` reads.
/// The wizard is driven through a pseudo-terminal, because it refuses a run
/// with no terminal and reads its keys in raw mode.
#[test]
fn answering_the_questions_of_a_new_config_writes_the_file() -> io::Result<()> {
    let root = new_scratch()?;
    let config = root.join("stash.toml");

    let mut wizard = pty::Wizard::start(
        &["configure", "--config", &config.display().to_string()],
        &root,
    )?;
    wizard
        .at("Mount point", pty::ENTER)?
        .at("Add a source?", &[pty::RIGHT, pty::ENTER].concat())?
        .at("Harnesses", pty::ENTER)?
        .at("Ask the agent for notes?", pty::ENTER)?
        .at("Customize advanced settings?", pty::ENTER)?
        .at("What next?", pty::ENTER)?
        // Decline the offer to create a mount, so the wizard finishes by
        // itself: a killed wizard writes no coverage and proves no exit.
        .at("Create the mount now?", &[pty::RIGHT, pty::ENTER].concat())?;
    assert_eq!(wizard.finished()?, 0, "the wizard should exit 0");

    let written = await_change(&config, "")?;
    assert!(
        written.contains("version = 1"),
        "the wizard should write a versioned config, wrote:\n{written}"
    );
    // The default mount point comes from the directory the wizard runs in, so
    // this also holds the wizard to the scratch root of the test. The root is
    // resolved first, because on macOS `/tmp` is a link to `/private/tmp` and
    // the wizard writes the resolved path.
    let resolved = std::fs::canonicalize(&root)?;
    assert!(
        written.contains(&format!("mount_point = \"{}", resolved.display())),
        "the mount point should sit under {}, wrote:\n{written}",
        resolved.display()
    );
    std::fs::remove_dir_all(root)
}

/// Ctrl-C ends the wizard, and it writes nothing. The wizard owns the file, so
/// a user who changes their mind must not be left with a part of a config.
#[test]
fn cancelling_a_question_ends_the_wizard_and_writes_no_config() -> io::Result<()> {
    let root = new_scratch()?;
    let config = root.join("stash.toml");

    let mut wizard = pty::Wizard::start(
        &["configure", "--config", &config.display().to_string()],
        &root,
    )?;
    wizard.at("Mount point", pty::CTRL_C)?;
    let code = wizard.finished()?;

    assert_eq!(code, 0, "a cancelled wizard should exit 0");
    assert!(
        !config.exists(),
        "a cancelled wizard wrote {}",
        config.display()
    );
    std::fs::remove_dir_all(root)
}

/// The wizard edits the file as a document, so a comment and a key that no
/// answer touches stay as they were. This answers one question, so the wizard
/// must write the file again: a wizard that wrote nothing, or that wrote the
/// file from its values alone, fails one of the assertions.
#[test]
fn editing_an_existing_config_keeps_its_comments_and_untouched_keys() -> io::Result<()> {
    let root = new_scratch()?;
    let config = root.join("stash.toml");
    let before = "# the comment of a person\nversion = 1\n\
                  mount_point = \"/tmp/kept-mount\"\nharnesses = [\"claude\"]\n";
    std::fs::write(&config, before)?;

    let mut wizard = pty::Wizard::start(
        &["configure", "--config", &config.display().to_string()],
        &root,
    )?;
    // The menu lists Save, then Edit mount point, then Add a source, then Edit
    // harnesses. Three steps down reaches the harnesses, where Space turns the
    // one harness of the file off.
    let down = [pty::DOWN, pty::DOWN, pty::DOWN, pty::ENTER].concat();
    wizard
        .at("What next?", &down)?
        .at("Harnesses", &[pty::SPACE, pty::ENTER].concat())?
        // With no harness left, the wizard asks nothing about notes and goes
        // back to the menu, where Save writes the file.
        .at("What next?", pty::ENTER)?
        .at("Create the mount now?", &[pty::RIGHT, pty::ENTER].concat())?;
    assert_eq!(wizard.finished()?, 0, "the wizard should exit 0");

    let after = await_change(&config, before)?;
    assert!(
        after.contains("# the comment of a person"),
        "the wizard dropped the comment of the file, wrote:\n{after}"
    );
    assert!(
        after.contains("/tmp/kept-mount"),
        "the wizard changed a mount point that no answer touched, wrote:\n{after}"
    );
    assert!(
        !after.contains("claude"),
        "the answer should have taken the harness out, wrote:\n{after}"
    );
    std::fs::remove_dir_all(root)
}

/// A well-formed ARN of no memory. The wizard checks the shape of a key and
/// does not call the service, so a real memory is not needed.
const ARN: &str = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/notes-abcdefghij";

/// An answer that the `agentcore-memory` kind refuses, because it is no ARN.
const REFUSED: &str = "not-an-arn";

/// Answering the questions of a source writes its table. This is the config
/// that a user gets on a first run, and the questions come from the kind's
/// schema (`stash_config::schema`), so it covers the questions of a kind and
/// not only the keys of the file.
#[test]
fn answering_the_questions_of_a_source_writes_its_table() -> io::Result<()> {
    let root = new_scratch()?;
    let config = root.join("stash.toml");

    let mut wizard = pty::Wizard::start(
        &["configure", "--config", &config.display().to_string()],
        &root,
    )?;
    wizard
        .at("Mount point", pty::ENTER)?
        .at("Add a source?", pty::ENTER)?
        // The first kind of the list, and the only one whose keys need no
        // endpoint: `agentcore-memory`.
        .at("Kind", pty::ENTER)?
        .at("Name", &[b"mem".as_slice(), pty::ENTER].concat())?
        .at("Memory ARN", &[ARN.as_bytes(), pty::ENTER].concat())?
        .at("Auth", pty::ENTER)?
        .at("AWS profile", pty::ENTER)?
        .at("Endpoint URL", pty::ENTER)?
        .at("Namespaces", pty::ENTER)?
        .at("Write notes?", pty::ENTER)?
        .at("Write trajectory?", pty::ENTER)?
        .at("Customize this source?", pty::ENTER)?
        .at("Add another source?", pty::ENTER)?
        .at("Harnesses", pty::ENTER)?
        .at("Ask the agent for notes?", pty::ENTER)?
        .at("Customize advanced settings?", pty::ENTER)?
        .at("What next?", pty::ENTER)?
        // Decline the offer to create a mount, so the wizard finishes by
        // itself: a killed wizard writes no coverage and proves no exit.
        .at("Create the mount now?", &[pty::RIGHT, pty::ENTER].concat())?;
    assert_eq!(wizard.finished()?, 0, "the wizard should exit 0");

    let written = await_change(&config, "")?;
    assert!(
        written.contains("[sources.mem]") && written.contains("kind = \"agentcore-memory\""),
        "the answers should write the table of the source, wrote:\n{written}"
    );
    assert!(
        written.contains(ARN),
        "the table should hold the ARN that was answered, wrote:\n{written}"
    );
    std::fs::remove_dir_all(root)
}

/// A key that its kind refuses is not taken: the wizard asks again, and the
/// file never holds the refused answer. Without this, the wizard would write a
/// config that `create` then rejects.
#[test]
fn a_key_that_the_kind_refuses_is_asked_again_and_never_written() -> io::Result<()> {
    let root = new_scratch()?;
    let config = root.join("stash.toml");

    let mut wizard = pty::Wizard::start(
        &["configure", "--config", &config.display().to_string()],
        &root,
    )?;
    wizard
        .at("Mount point", pty::ENTER)?
        .at("Add a source?", pty::ENTER)?
        .at("Kind", pty::ENTER)?
        .at("Name", &[b"mem".as_slice(), pty::ENTER].concat())?
        // Not an ARN. The kind refuses it, so the wizard asks for the ARN
        // again instead of taking it. The refused text stays in the field, so
        // the next answer clears it first.
        .at("Memory ARN", &[REFUSED.as_bytes(), pty::ENTER].concat())?
        .at(
            "Memory ARN",
            &[
                pty::BACKSPACE.repeat(REFUSED.len()).as_slice(),
                ARN.as_bytes(),
                pty::ENTER,
            ]
            .concat(),
        )?
        .at("Auth", pty::ENTER)?
        .at("AWS profile", pty::ENTER)?
        .at("Endpoint URL", pty::ENTER)?
        .at("Namespaces", pty::ENTER)?
        .at("Write notes?", pty::ENTER)?
        .at("Write trajectory?", pty::ENTER)?
        .at("Customize this source?", pty::ENTER)?
        .at("Add another source?", pty::ENTER)?
        .at("Harnesses", pty::ENTER)?
        .at("Ask the agent for notes?", pty::ENTER)?
        .at("Customize advanced settings?", pty::ENTER)?
        .at("What next?", pty::ENTER)?
        // Decline the offer to create a mount, so the wizard finishes by
        // itself: a killed wizard writes no coverage and proves no exit.
        .at("Create the mount now?", &[pty::RIGHT, pty::ENTER].concat())?;
    assert_eq!(wizard.finished()?, 0, "the wizard should exit 0");

    let written = await_change(&config, "")?;
    assert!(
        !written.contains(REFUSED),
        "the refused answer reached the file:\n{written}"
    );
    assert!(
        written.contains(ARN),
        "the answer that the kind takes should be in the file, wrote:\n{written}"
    );
    std::fs::remove_dir_all(root)
}

/// The file at `path`, once the wizard has written something other than `was`.
/// Waiting for the file to differ keeps a test from reading the file that it
/// wrote itself, before the wizard saved.
fn await_change(path: &std::path::Path, was: &str) -> io::Result<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        match std::fs::read_to_string(path) {
            Ok(text) if text != was && !text.is_empty() => return Ok(text),
            _ => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
    Err(io::Error::other(format!(
        "the wizard did not change {} within 20s",
        path.display()
    )))
}

/// A scratch root whose control directory has the mode that a control root
/// needs.
fn new_scratch() -> io::Result<std::path::PathBuf> {
    let root = scratch_dir();
    std::fs::create_dir_all(root.join("control"))?;
    std::fs::set_permissions(root.join("control"), std::fs::Permissions::from_mode(0o700))?;
    Ok(root)
}
