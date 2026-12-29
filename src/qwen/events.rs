use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read},
    sync::mpsc::SyncSender,
    thread::{self, JoinHandle},
};

pub(crate) enum Message {
    Event(Value),
    Invalid(&'static str),
    Closed,
}

pub(crate) fn read_pipe(
    pipe: impl Read + Send + 'static,
    limit: usize,
    event_pipe: bool,
    sender: SyncSender<Message>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("opencode-output".into())
        .spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut line = Vec::new();
            let mut discarded = 0usize;
            loop {
                match bounded_line(&mut reader, &mut line, limit) {
                    Ok(false) => break,
                    Ok(true) if event_pipe && !line.iter().all(u8::is_ascii_whitespace) => {
                        match serde_json::from_slice::<Value>(&line) {
                            Ok(value) if value.is_object() => {
                                if sender.send(Message::Event(value)).is_err() {
                                    break;
                                }
                            }
                            _ => {
                                let _ =
                                    sender.send(Message::Invalid("invalid OpenCode JSON event"));
                                break;
                            }
                        }
                    }
                    Ok(true) if !event_pipe => {
                        discarded = discarded.saturating_add(line.len());
                        if discarded > limit.saturating_mul(8) {
                            let _ = sender.send(Message::Invalid("OpenCode stderr limit exceeded"));
                            break;
                        }
                    }
                    Ok(true) => {}
                    Err(_) => {
                        let _ = sender.send(Message::Invalid(
                            "OpenCode output line exceeded its limit or failed to read",
                        ));
                        break;
                    }
                }
            }
            let _ = sender.send(Message::Closed);
        })
}

fn bounded_line(reader: &mut impl BufRead, line: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
    line.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(!line.is_empty());
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        if line.len() + count > limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line limit"));
        }
        line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

#[derive(Default)]
pub(crate) struct Output {
    pub session: Option<String>,
    pub seen_session: bool,
    pub text: String,
    pub finished: bool,
    pub tokens: Vec<Value>,
    pub tool: bool,
    retry: Option<(String, usize)>,
}

impl Output {
    pub(crate) fn observe(
        &mut self,
        value: &Value,
        report_limit: usize,
        retry_limit: usize,
    ) -> Result<bool, &'static str> {
        if let Some(id) = value["sessionID"].as_str() {
            if id.len() > 128
                || !id.starts_with("ses_")
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err("invalid OpenCode session ID");
            }
            if self
                .session
                .as_deref()
                .is_some_and(|expected| id != expected)
            {
                return Err("OpenCode changed the session ID");
            }
            self.session = Some(id.to_owned());
            self.seen_session = true;
        }
        let part = &value["part"];
        match value["type"].as_str() {
            Some("step_start") => {
                self.finished = false;
                self.tool = false;
            }
            Some("text") => {
                let text = part["text"].as_str().ok_or("text event has no text")?;
                if self.text.len() + text.len() > report_limit {
                    return Err("agent report exceeded its byte limit");
                }
                self.text.push_str(text);
                self.retry = None;
                self.tool = false;
                return Ok(true);
            }
            Some("tool_use") => {
                self.tool = matches!(
                    part["state"]["status"].as_str(),
                    Some("pending" | "running")
                );
                self.retry = None;
                return Ok(true);
            }
            Some("step_finish") => {
                self.finished = part["reason"] == "stop";
                self.tool = false;
                if !part["tokens"].is_null() {
                    if self.tokens.len() >= 64 {
                        return Err("too many OpenCode steps");
                    }
                    self.tokens.push(part["tokens"].clone());
                }
                self.retry = None;
                return Ok(true);
            }
            Some("error") => return Err("OpenCode reported an error"),
            Some("retry") => {
                let error = value["error"]["type"].as_str().unwrap_or("unknown");
                let key = format!("{error}:{}", value["error"]["status"]);
                let count = self
                    .retry
                    .as_ref()
                    .filter(|(previous, _)| *previous == key)
                    .map_or(1, |(_, count)| count + 1);
                self.retry = Some((key, count));
                if count >= retry_limit {
                    return Err("OpenCode repeated the same error");
                }
            }
            _ => {}
        }
        Ok(false)
    }

    pub(crate) fn valid(&self) -> bool {
        self.finished && self.seen_session && !self.text.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_final_event_and_same_session_required() {
        let mut output = Output::default();
        output
            .observe(
                &json!({"type":"text","sessionID":"ses_example","part":{"text":"ORCHID"}}),
                1024,
                3,
            )
            .unwrap();
        assert!(!output.valid());
        output.observe(&json!({"type":"step_finish","sessionID":"ses_example","part":{"reason":"stop","tokens":{"input":123}}}), 1024, 3).unwrap();
        assert!(output.valid());
        assert!(
            output
                .observe(
                    &json!({"type":"step_start","sessionID":"ses_different"}),
                    1024,
                    3
                )
                .is_err()
        );
    }

    #[test]
    fn bounds_json_line_and_accumulated_report() {
        let mut line = Vec::new();
        let mut reader = BufReader::with_capacity(2, &b"abcdef\n"[..]);
        assert!(bounded_line(&mut reader, &mut line, 4).is_err());
        assert!(line.len() <= 4);
        let mut output = Output::default();
        assert!(
            output
                .observe(&json!({"type":"text","part":{"text":"too long"}}), 4, 3)
                .is_err()
        );
        assert!(output.text.is_empty());
    }

    #[test]
    fn repeated_retry_stops_without_a_progress_signal() {
        let mut output = Output::default();
        let event = json!({"type":"retry","error":{"type":"provider.transport","status":503}});
        for _ in 0..2 {
            assert!(!output.observe(&event, 1024, 3).unwrap());
        }
        assert!(output.observe(&event, 1024, 3).is_err());
    }
}
