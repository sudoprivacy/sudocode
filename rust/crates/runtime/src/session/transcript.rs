//! Identify and replay a transcript from one locked inode (or one immutable
//! backend object). A migrated legacy log may have a prefix from the previous
//! writer: shared record numbering starts at the first checkpoint.
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

use super::{history, Session, SessionError};
use crate::fs_backend::{FsBackend, SnapshotReader};
use crate::json::JsonValue;
use crate::session_history::{self, Selection};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Shared,
    Records,
    LegacyLines { nonempty: bool },
    Document,
}

pub(crate) struct Transcript {
    reader: BufReader<Box<dyn SnapshotReader>>,
    pub(crate) format: Format,
}

impl Transcript {
    pub(crate) fn open(fs: &dyn FsBackend, path: &Path) -> Result<Self, SessionError> {
        let mut reader = BufReader::new(fs.open_snapshot(&path.to_string_lossy())?);
        let (format, offset) = Self::locate(&mut reader)?;
        reader.seek(SeekFrom::Start(offset))?;
        Ok(Self { reader, format })
    }

    fn locate(reader: &mut (impl BufRead + Seek)) -> Result<(Format, u64), SessionError> {
        let mut line = Vec::new();
        let mut offset = 0;
        let mut plain = Format::LegacyLines { nonempty: false };
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if offset == 0 && history::is_record_history(&line) {
                return Ok((Format::Records, 0));
            }
            let text = match std::str::from_utf8(&line) {
                Ok(text) => text,
                Err(_) if offset > 0 && !line.ends_with(b"\n") => break,
                Err(error) => {
                    return Err(SessionError::Format(format!(
                        "invalid session UTF-8: {error}"
                    )))
                }
            };
            let first =
                matches!(plain, Format::LegacyLines { nonempty: false }) && !text.trim().is_empty();
            let contains_checkpoint = text.contains("history_checkpoint");
            if first || contains_checkpoint {
                if first {
                    plain = Format::LegacyLines { nonempty: true };
                }
                match JsonValue::parse(text) {
                    Ok(value) if first && Session::is_snapshot(&value) => {
                        // A legacy stream may have appended its migration
                        // checkpoint after this complete JSON snapshot.
                        plain = Format::Document;
                    }
                    // Pretty-printed single JSON documents may contain arbitrary
                    // strings or nested objects resembling transcript records.
                    Err(_) if first && text.trim_start().starts_with('{') => {
                        plain = Format::Document;
                        // Detect a standalone document without materializing its
                        // contents. Otherwise the migration marker may follow
                        // this legacy prefix and supersede it for replay.
                        reader.seek(SeekFrom::Start(offset))?;
                        let mut doc = serde_json::Deserializer::from_reader(&mut *reader);
                        if <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut doc)
                            .is_ok()
                            && doc.end().is_ok()
                        {
                            return Ok((Format::Document, 0));
                        }
                        reader.seek(SeekFrom::Start(offset + line.len() as u64))?;
                    }
                    Ok(value)
                        if contains_checkpoint
                            && value
                                .as_object()
                                .and_then(|o| o.get("type"))
                                .and_then(JsonValue::as_str)
                                == Some("history_checkpoint") =>
                    {
                        return Ok((Format::Shared, offset))
                    }
                    Err(error)
                        if contains_checkpoint
                            && text.ends_with('\n')
                            && plain != Format::Document =>
                    {
                        return Err(SessionError::Format(error.to_string()))
                    }
                    _ => {}
                }
            }
            offset += line.len() as u64;
        }
        Ok((plain, 0))
    }

    fn bytes(self) -> Result<Vec<u8>, SessionError> {
        Ok(self.reader.into_inner().into_bytes()?)
    }

    pub(crate) fn load(self) -> Result<Session, SessionError> {
        let session = match self.format {
            Format::Shared => session_history::replay_from(self.reader, Selection::Latest)?,
            Format::LegacyLines { nonempty } => Session::legacy_records(self.reader, nonempty)?,
            Format::Document | Format::Records => {
                let bytes = self.bytes()?;
                return Session::from_persisted_contents(session_history::decode(&bytes)?);
            }
        };
        Ok(session.repair_loaded(false))
    }

    pub(crate) fn selected(
        self,
        head: Option<&str>,
        latest_legacy: bool,
    ) -> Result<Session, SessionError> {
        match self.format {
            Format::Records => {
                let graph = history::HistoryGraph::decode(&self.bytes()?)?;
                match head {
                    Some(id) => Ok(graph.revision_session(id)?),
                    None if latest_legacy => Ok(graph.completed_session(None)?),
                    None => Err(SessionError::Format(
                        "shared history context revision missing".into(),
                    )),
                }
            }
            Format::Shared => session_history::replay_from(
                self.reader,
                if latest_legacy {
                    Selection::Latest
                } else {
                    Selection::Head(head)
                },
            ),
            _ => Err(SessionError::Format("shared history missing".into())),
        }
    }

    pub(crate) fn ancestry(self, head: Option<&str>) -> Result<Vec<String>, SessionError> {
        match self.format {
            Format::Records => {
                let graph = history::HistoryGraph::decode(&self.bytes()?)?;
                Ok(head
                    .map(|id| graph.ancestry(id))
                    .transpose()?
                    .unwrap_or_default())
            }
            Format::Shared => session_history::ancestry(self.reader, head),
            _ => Err(SessionError::Format("shared history missing".into())),
        }
    }

    // Legacy upgrades identify messages before repairing interrupted tools.
    pub(crate) fn upgrade(self) -> Result<String, SessionError> {
        match self.format {
            Format::LegacyLines { nonempty } => {
                Session::legacy_records(self.reader, nonempty)?.legacy_checkpoint()
            }
            Format::Document => {
                let bytes = self.bytes()?;
                Session::upgrade_legacy_transcript(session_history::decode(&bytes)?)
            }
            _ => Err(SessionError::Format("expected legacy transcript".into())),
        }
    }
}
