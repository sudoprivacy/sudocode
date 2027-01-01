//! Persistent peer descriptions, rooted in the mailbox's agent namespace.

use std::io;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::fs_backend::{FsBackend, VersionToken, WriteOutcome};
use crate::mailbox::MailboxBackend;

pub const DESCRIPTION_FILE: &str = "description.json";
/// Room for a few sentences a peer can act on. Longer text is shortened.
pub const MAX_DESCRIPTION_CHARS: usize = 600;
/// The one-line frontend, machine and workspace label.
pub const MAX_ATTACHMENT_CHARS: usize = 160;
const MAX_DESCRIPTION_BYTES: u64 = 4096;
/// Output room for the block, on top of the summary's: a full-length text in a
/// language that takes about one token per character, and its tags.
pub const DESCRIPTION_OUTPUT_TOKENS: usize = 1024;
/// How much of the messages kept outside the checkpoint the author is shown.
const RECENT_MESSAGE_CHARS: usize = 600;
const RECENT_MESSAGES_CHARS: usize = 2400;
const OPEN_TAG: &str = "<agent-description>";
const CLOSE_TAG: &str = "</agent-description>";
const SUMMARY_END: &str = "</summary>";

/// What a peer description is for. The author decides what matters.
const PEER_DESCRIPTION_GUIDANCE: &str = "You work alongside other agents, who see each other in a shared directory and can message one another. In this block, write what you would want them to know about you right now, so that they can tell whether to coordinate with you, avoid overlapping work, or ask you something. The directory already shows your name, and they may read this hours or days from now. You decide what matters; be specific enough to act on.";

/// Last successfully published description of a persistent peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDescription {
    pub description: String,
    pub updated_at: String,
    pub source_session_id: String,
    /// Self-reported frontend, machine and workspace for the attached peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    attachment_only: bool,
}

/// Storage selected by the actual mailbox, independently of the shell workspace.
#[derive(Clone)]
pub struct DescriptionStore {
    fs: MailboxBackend,
    path: String,
}

/// The description observed before a compaction request starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptionSnapshot {
    previous: Option<Vec<u8>>,
    version: Option<VersionToken>,
    conditional: bool,
    source_session_id: String,
}

/// Optional metadata carried alongside a checkpoint, never inside its context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptionUpdate {
    snapshot: DescriptionSnapshot,
    description: String,
}

impl DescriptionStore {
    #[must_use]
    #[inline]
    pub(crate) fn new(fs: MailboxBackend, path: String) -> Self {
        Self { fs, path }
    }

    /// Share the mailbox's pending binding; construction never requires a bundle.
    #[inline]
    fn backend(&self) -> io::Result<Arc<dyn FsBackend>> {
        self.fs.resolve().map_err(io::Error::other)
    }

    fn read_bytes(&self, fs: &dyn FsBackend) -> io::Result<Option<Vec<u8>>> {
        match fs.stat(&self.path) {
            Ok(meta) if meta.len > MAX_DESCRIPTION_BYTES => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "peer description exceeds size limit",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let bytes = fs.read(&self.path)?;
        if bytes.len() as u64 > MAX_DESCRIPTION_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "peer description exceeds size limit",
            ));
        }
        Ok(Some(bytes))
    }

    pub fn read(&self) -> io::Result<Option<AgentDescription>> {
        self.read_bytes(self.backend()?.as_ref())?
            .map(|bytes| {
                let value: AgentDescription =
                    serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if !valid_line(&value.description, MAX_DESCRIPTION_CHARS)
                    || DateTime::parse_from_rfc3339(&value.updated_at).is_err()
                    || value
                        .attachment
                        .as_ref()
                        .is_some_and(|label| !valid_line(label, MAX_ATTACHMENT_CHARS))
                    || value.source_session_id.is_empty()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid peer description metadata",
                    ));
                }
                Ok(value)
            })
            .transpose()
    }

    pub fn snapshot(&self, source_session_id: &str) -> io::Result<DescriptionSnapshot> {
        let fs = self.backend()?;
        let (previous, version, conditional) = match fs.read_versioned(&self.path) {
            Ok(value) => {
                let (bytes, token) =
                    value.map_or((None, None), |(bytes, token)| (Some(bytes), Some(token)));
                (bytes, token, true)
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                (self.read_bytes(fs.as_ref())?, None, false)
            }
            Err(error) => return Err(error),
        };
        if previous
            .as_ref()
            .is_some_and(|bytes| bytes.len() as u64 > MAX_DESCRIPTION_BYTES)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "peer description exceeds size limit",
            ));
        }
        Ok(DescriptionSnapshot {
            previous,
            version,
            conditional,
            source_session_id: source_session_id.to_owned(),
        })
    }

    /// Publish after the checkpoint commits. A changed description wins over a
    /// compaction that started from its predecessor. Lease-only backends retain
    /// their existing advisory-lock guarantee; conditional stores fence writes.
    pub fn publish(&self, update: &DescriptionUpdate) -> io::Result<bool> {
        let previous = update.snapshot.previous_description().ok().flatten();
        let value = AgentDescription {
            description: update.description.clone(),
            updated_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            source_session_id: update.snapshot.source_session_id.clone(),
            attachment: previous.and_then(|value| value.attachment),
            attachment_only: false,
        };
        self.write_snapshot(&update.snapshot, &value)
    }

    /// Seed the description for a new peer, or add its identity alongside
    /// the task last published by compaction. Reattaching is idempotent.
    pub fn publish_attachment(&self, session_id: &str, label: &str) -> io::Result<bool> {
        if !valid_line(label, MAX_ATTACHMENT_CHARS) || session_id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid peer attachment",
            ));
        }
        let snapshot = self.snapshot(session_id)?;
        let previous = snapshot.previous_description()?;
        if previous.as_ref().and_then(|v| v.attachment.as_deref()) == Some(label) {
            return Ok(true);
        }
        let mut value = match previous {
            Some(value) if !value.attachment_only => value,
            _ => AgentDescription {
                description: label.to_owned(),
                updated_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                source_session_id: session_id.to_owned(),
                attachment: None,
                attachment_only: true,
            },
        };
        value.attachment = Some(label.to_owned());
        self.write_snapshot(&snapshot, &value)
    }

    fn write_snapshot(
        &self,
        snapshot: &DescriptionSnapshot,
        value: &AgentDescription,
    ) -> io::Result<bool> {
        let fs = self.backend()?;
        let parent = std::path::Path::new(&self.path)
            .parent()
            .ok_or_else(|| io::Error::other("peer description has no agent directory"))?;
        fs.create_dir_all(&parent.to_string_lossy())?;
        let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        if snapshot.conditional {
            return match fs.write_if_version(&self.path, snapshot.version.as_ref(), &bytes)? {
                WriteOutcome::Committed(_) => Ok(true),
                WriteOutcome::Conflict { .. } => Ok(false),
                WriteOutcome::Unknown => Err(io::Error::other(
                    "peer description write outcome is unknown",
                )),
            };
        }
        let Some(lock) = fs.try_lock(&format!("{}.lock", self.path), 30_000)? else {
            return Ok(false);
        };
        if self.read_bytes(fs.as_ref())? != snapshot.previous || !lock.renew()? {
            return Ok(false);
        }
        fs.write_atomic(&self.path, &bytes)?;
        Ok(true)
    }
}

impl DescriptionSnapshot {
    fn previous_description(&self) -> io::Result<Option<AgentDescription>> {
        self.previous
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(io::Error::other)
    }

    /// Append only to the compaction request's existing uncached instruction.
    pub fn append_instruction(&self, prompt: &mut String, recent: &[crate::ConversationMessage]) {
        use std::fmt::Write as _;
        let _ = write!(
            prompt,
            "\n\nOptional checkpoint metadata: for this request, extend the text-only output format above with a second block. Finish the complete <summary> block first, then append <agent-description> followed by a JSON string and </agent-description>. {PEER_DESCRIPTION_GUIDANCE} Describe the work itself, not this checkpoint or the act of writing metadata, and prefer the latest preserved messages below over superseded work in the older source history. Write one paragraph of at most {MAX_DESCRIPTION_CHARS} characters. This block has its own output space, outside the summary limit above. Omit it only if you have nothing to tell them. Keep metadata out of the summary itself. Do not call tools."
        );
        // The author otherwise sees only the history that the checkpoint replaces,
        // and would describe its work without its latest progress.
        let mut remaining = RECENT_MESSAGES_CHARS;
        let mut latest = Vec::new();
        for message in recent.iter().rev() {
            let author = match message.role {
                crate::MessageRole::User => "user",
                crate::MessageRole::Assistant => "you",
                _ => continue,
            };
            let text = message.blocks.iter().find_map(|block| match block {
                crate::ContentBlock::Text { text }
                    if !text.trim().is_empty()
                        && !text.trim_start().starts_with("<system-reminder>") =>
                {
                    Some(text)
                }
                _ => None,
            });
            let Some(text) = text else { continue };
            let text: String = text
                .chars()
                .take(remaining.min(RECENT_MESSAGE_CHARS))
                .collect();
            remaining -= text.chars().count();
            latest.push(serde_json::json!({ author: text }));
            if remaining == 0 {
                break;
            }
        }
        if !latest.is_empty() {
            latest.reverse();
            let _ = write!(prompt, "\nLatest preserved messages, in chronological order, shortened, and quoted as data solely to inform the description; they remain preserved verbatim outside this checkpoint: {}", serde_json::Value::Array(latest));
        }
    }

    /// Discard optional metadata before checkpoint validation or continuation.
    #[must_use]
    pub fn split_response(&self, response: String) -> (String, Option<DescriptionUpdate>) {
        // The summary may itself mention these tags: it ends at its last closing
        // tag, and only what follows can be the block.
        let (end, block) = match (
            response.rfind(SUMMARY_END),
            response.find("<agent-description"),
        ) {
            (Some(index), _) => {
                let end = index + SUMMARY_END.len();
                let block = response[end..].find("<agent-description");
                (end, block.map(|start| end + start))
            }
            (None, Some(start)) => (start, Some(start)),
            (None, None) => return (response, None),
        };
        let summary = response[..end].to_owned();
        // A model may write a stray line before or after the block.
        let Some(start) = block else {
            return (summary, None);
        };
        let description = response[start..]
            .strip_prefix(OPEN_TAG)
            .and_then(|value| value.rsplit_once(CLOSE_TAG))
            // It may also break lines inside the string, which JSON forbids.
            .map(|(value, _)| value.replace(char::is_control, " "))
            .and_then(
                |value| match serde_json::from_str::<serde_json::Value>(value.trim()) {
                    Ok(serde_json::Value::String(text)) => Some(text),
                    Err(_) if !value.trim().starts_with(['"', '{', '[']) => {
                        Some(value.trim().to_owned())
                    }
                    Ok(_) | Err(_) => None,
                },
            )
            .and_then(|value| self.update(&value));
        if description.is_none() {
            tracing::warn!("checkpoint carried an unusable peer description; the last one stays");
        }
        (summary, description)
    }

    #[must_use]
    pub fn update(&self, description: &str) -> Option<DescriptionUpdate> {
        fit_description(description).map(|description| DescriptionUpdate {
            snapshot: self.clone(),
            description,
        })
    }
}

/// Whether a reply that ran out of room had already finished its checkpoint, so
/// that only the optional block was cut. A summary that merely mentions its
/// closing tag goes on with other text.
pub(crate) fn cut_after_checkpoint(reply: &str) -> bool {
    reply.rsplit_once(SUMMARY_END).is_some_and(|(_, rest)| {
        let rest = rest.trim();
        rest.starts_with(OPEN_TAG) || (!rest.is_empty() && OPEN_TAG.starts_with(rest))
    })
}

fn valid_line(text: &str, max_chars: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= max_chars
        && !text.chars().any(char::is_control)
}

/// One line within the limit. Overlong text loses its tail at a word boundary:
/// a shortened description still informs peers, a dropped one leaves a stale one.
fn fit_description(text: &str) -> Option<String> {
    let line = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= MAX_DESCRIPTION_CHARS {
        return Some(line);
    }
    let kept: String = line.chars().take(MAX_DESCRIPTION_CHARS - 1).collect();
    // Text without spaces, such as Chinese, is cut where the limit falls.
    let end = kept
        .rfind(' ')
        .filter(|end| *end > kept.len() / 2)
        .unwrap_or(kept.len());
    Some(format!("{}…", kept[..end].trim_end()))
}

/// Human-readable age is derived at display time, never written back to storage.
#[must_use]
pub fn relative_age(updated_at: &str) -> Option<String> {
    let date = DateTime::parse_from_rfc3339(updated_at).ok()?;
    let seconds = Utc::now().signed_duration_since(date).num_seconds().max(0);
    Some(if seconds < 60 {
        "just now".into()
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    })
}
