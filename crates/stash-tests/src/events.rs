use std::time::{Duration, Instant};

use aws_sdk_bedrockagentcore::types::PayloadType;

use crate::provision::{Error, config};

const EVENT_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub struct Turn {
    pub role: String,
    pub text: String,
}

impl Turn {
    pub fn is(&self, role: &str) -> bool {
        self.role.eq_ignore_ascii_case(role)
    }
}

pub async fn events_for(memory_id: &str, actor: &str) -> Result<Vec<Vec<Turn>>, Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    grouped(&client, memory_id, actor).await
}

pub async fn await_events(
    memory_id: &str,
    actor: &str,
    count: usize,
) -> Result<Vec<Vec<Turn>>, Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    let mut seen = Vec::new();
    let deadline = Instant::now() + EVENT_TIMEOUT;

    while Instant::now() < deadline {
        seen = grouped(&client, memory_id, actor).await?;
        if seen.len() >= count {
            return Ok(seen);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    Ok(seen)
}

pub async fn await_event_containing(
    memory_id: &str,
    actor: &str,
    needle: &str,
) -> Result<Vec<String>, Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    let mut seen = Vec::new();
    let deadline = Instant::now() + EVENT_TIMEOUT;

    while Instant::now() < deadline {
        seen = lines(&grouped(&client, memory_id, actor).await?);
        if seen.iter().any(|text| text.contains(needle)) {
            return Ok(seen);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    Ok(seen)
}

pub fn lines(events: &[Vec<Turn>]) -> Vec<String> {
    turns(events)
        .map(|turn| format!("[{}] {}", turn.role, turn.text))
        .collect()
}

pub fn texts(events: &[Vec<Turn>]) -> Vec<&str> {
    turns(events).map(|turn| turn.text.as_str()).collect()
}

pub fn occurrences(events: &[Vec<Turn>], needle: &str) -> usize {
    turns(events)
        .filter(|turn| turn.text.contains(needle))
        .count()
}

fn turns(events: &[Vec<Turn>]) -> impl Iterator<Item = &Turn> {
    events.iter().flatten()
}

fn is_not_found(
    err: Option<&aws_sdk_bedrockagentcore::operation::list_sessions::ListSessionsError>,
) -> bool {
    err.is_some_and(|e| e.is_resource_not_found_exception())
}

async fn grouped(
    client: &aws_sdk_bedrockagentcore::Client,
    memory_id: &str,
    actor: &str,
) -> Result<Vec<Vec<Turn>>, Error> {
    let sessions = match client
        .list_sessions()
        .memory_id(memory_id)
        .actor_id(actor)
        .max_results(100)
        .send()
        .await
    {
        Ok(sessions) => sessions,
        Err(e) if is_not_found(e.as_service_error()) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };

    let mut out = Vec::new();
    for session in sessions.session_summaries() {
        let events = client
            .list_events()
            .memory_id(memory_id)
            .actor_id(actor)
            .session_id(session.session_id())
            .include_payloads(true)
            .max_results(100)
            .send()
            .await?;

        for event in events.events() {
            let mut turns = Vec::new();
            for payload in event.payload() {
                if let PayloadType::Conversational(turn) = payload {
                    let text = turn.content().and_then(|c| match c {
                        aws_sdk_bedrockagentcore::types::Content::Text(t) => Some(t.as_str()),
                        _ => None,
                    });
                    if let Some(text) = text {
                        turns.push(Turn {
                            role: turn.role().as_str().to_string(),
                            text: text.to_string(),
                        });
                    }
                }
            }
            if !turns.is_empty() {
                out.push(turns);
            }
        }
    }
    Ok(out)
}
