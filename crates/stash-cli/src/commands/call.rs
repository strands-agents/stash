//! `stash tool call` — call one tool of a mount's source, and write its result
//! into the mount.
//!
//! ```text
//! stash tool call team issues/search_issues --input '{"q": "bug"}'
//! ```

use serde_json::Value;
use std::io::Read as _;

use stash_daemon::control::{CallResult, MAX_REQUEST_BYTES};
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError};

use crate::ToolCallArgs;
use crate::output::out;

pub fn run(args: ToolCallArgs, home: &StashHome) -> i32 {
    let Some((source, tool)) = args.tool.split_once('/') else {
        tracing::error!(
            "name the tool as SOURCE/TOOL, as `stash tool list {}` prints it, not {:?}",
            args.name,
            args.tool
        );
        return 1;
    };
    let input = match read_input(&args).and_then(|text| input_of(&text)) {
        Ok(input) => input,
        Err(message) => {
            tracing::error!("{message}");
            return 1;
        }
    };
    // Like `search`, this asks a serving mount, so it never starts a daemon.
    let client =
        ControlClient::new(home.control_socket()).with_request_timeout(ControlClient::CALL_TIMEOUT);
    match client.call_tool(args.name.clone(), source.into(), tool.into(), input) {
        Ok(result) => {
            out!("{}", printed(&result));
            0
        }
        Err(ControlError::NoDaemon(_)) => {
            tracing::error!(
                "no mount {:?} is being served: the daemon is not running",
                args.name
            );
            1
        }
        Err(error) => {
            tracing::error!("{error}");
            1
        }
    }
}

/// The most bytes of the input: a control request is at most
/// `MAX_REQUEST_BYTES`, and the rest of the request needs a little of it.
pub(crate) const MAX_INPUT_BYTES: usize = MAX_REQUEST_BYTES as usize - 64 * 1024;

/// The text of `--input`, or of the file or stdin that `--input-file` names,
/// read up to one byte past [`MAX_INPUT_BYTES`] so that `input_of` refuses it.
fn read_input(args: &ToolCallArgs) -> Result<String, String> {
    let Some(path) = &args.input_file else {
        return Ok(args.input.clone());
    };
    let limit = MAX_INPUT_BYTES as u64 + 1;
    let mut text = String::new();
    let read = match path.as_os_str() == "-" {
        true => std::io::stdin()
            .lock()
            .take(limit)
            .read_to_string(&mut text),
        false => {
            std::fs::File::open(path).and_then(|file| file.take(limit).read_to_string(&mut text))
        }
    };
    read.map(|_| text)
        .map_err(|error| format!("--input-file {}: {error}", path.display()))
}

fn input_of(text: &str) -> Result<Value, String> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "the input is {} bytes; a call takes at most {MAX_INPUT_BYTES}",
            text.len()
        ));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(input @ Value::Object(_)) => Ok(input),
        Ok(_) => Err("the input must be one JSON object, such as '{\"q\": \"bug\"}'".into()),
        Err(error) => Err(format!(
            "the input is not JSON: {error}. For an input with quotes, line breaks, or \
             code, write it to a file and pass --input-file PATH, or pass it on stdin \
             with --input-file -"
        )),
    }
}

/// What a call shows the agent: what the daemon made of the result, with the
/// folder lines when the agent needs them (`shown::call_output`). `stash tool
/// call` prints it, and `stash mcp` answers with it. A daemon that sends no
/// `shown` gets the folder lines here, so the agent can still find the files.
pub(crate) fn printed(result: &CallResult) -> String {
    if !result.shown.is_empty() {
        return result.shown.clone();
    }
    let names: Vec<String> = result
        .files
        .iter()
        .map(|file| {
            let dir = format!("{}/", result.dir.trim_end_matches('/'));
            file.strip_prefix(&dir).unwrap_or(file).to_string()
        })
        .collect();
    format!("  {}/\n  {}\n", result.dir, names.join("  "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_input_must_be_one_json_object() {
        assert_eq!(
            input_of(r#"{"q": "bug"}"#),
            Ok(serde_json::json!({ "q": "bug" }))
        );
        assert!(input_of("[1]").unwrap_err().contains("one JSON object"));
        let broken = input_of("{q: bug}").unwrap_err();
        assert!(
            broken.contains("not JSON") && broken.contains("--input-file PATH"),
            "an input that the shell quoting broke names the flag that avoids it: {broken}"
        );
        let large = format!(r#"{{"q": "{}"}}"#, "x".repeat(MAX_INPUT_BYTES));
        assert!(
            input_of(&large)
                .unwrap_err()
                .contains(&format!("a call takes at most {MAX_INPUT_BYTES}"))
        );
    }

    fn args(input: &str, input_file: Option<&std::path::Path>) -> ToolCallArgs {
        ToolCallArgs {
            name: "team".into(),
            tool: "issues/search".into(),
            input: input.into(),
            input_file: input_file.map(Into::into),
        }
    }

    #[test]
    fn an_input_file_gives_the_same_input_as_the_flag_with_quotes_and_line_breaks_kept() {
        let value = serde_json::json!({ "code": "print('it\'s')\nprint(\"x\")", "n": 2 });
        let text = value.to_string();
        let text = text.as_str();
        let path = std::env::temp_dir().join(format!("stash-input-{}.json", std::process::id()));
        std::fs::write(&path, text).unwrap();

        let from_file = read_input(&args("{}", Some(&path))).and_then(|t| input_of(&t));
        let from_flag = read_input(&args(text, None)).and_then(|t| input_of(&t));

        std::fs::remove_file(&path).unwrap();
        assert_eq!(from_file, from_flag);
        assert_eq!(from_file, Ok(value));
    }

    #[test]
    fn a_result_with_no_shown_text_prints_its_folder_and_its_files() {
        let dir = "/tmp/ctx/mcp/issues/_tools_results/search/20261025T093005123Z-a1b2c3d4";
        let result = CallResult {
            dir: dir.to_string(),
            files: vec![
                format!("{dir}/call_metadata.json"),
                format!("{dir}/content/structured.json"),
            ],
            shown: String::new(),
            is_error: false,
        };

        assert_eq!(
            printed(&result),
            format!("  {dir}/\n  call_metadata.json  content/structured.json\n")
        );
    }

    #[test]
    fn an_input_file_that_cannot_be_read_names_the_file() {
        let missing = std::path::Path::new("/nonexistent/stash-input.json");
        let error = read_input(&args("{}", Some(missing))).unwrap_err();
        assert!(
            error.contains("--input-file /nonexistent/stash-input.json"),
            "{error}"
        );
    }
}
