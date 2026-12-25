//! `WeKnora`'s structured retrieval contract. Only this projection can turn a
//! row into a candidate. No upstream field names become control metadata.
use super::{valid_key, MAX_RECEIPT};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use uuid::Uuid;

const MAX_ROWS: usize = 30;
const MAX_BODY: usize = 65536;
const MAX_PARTS: usize = 4;

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}
fn width(text: &str) -> usize {
    text.encode_utf16().count()
}

fn identifier(value: &Value) -> Option<&str> {
    let id = value.as_str()?;
    (id.len() == 36 && !Uuid::parse_str(id).ok()?.is_nil()).then_some(id)
}

fn canonical_faq(row: &Value, read: bool) -> Option<(String, Vec<String>)> {
    let question = normalize(
        row[if read {
            "faq_question"
        } else {
            "faq_standard_question"
        }]
        .as_str()?
        .trim(),
    );
    if question.is_empty() {
        return None;
    }
    let mut answers = Vec::new();
    let mut seen = BTreeSet::new();
    for answer in row["faq_answers"].as_array()? {
        let text = normalize(answer.as_str()?.trim());
        if !text.is_empty() && seen.insert(text.clone()) {
            answers.push(text);
        }
    }
    (!answers.is_empty()).then_some((question, answers))
}

// Prefer an unambiguous complete sentence with its trailing whitespace.
// Don't split abbreviations, decimal numbers, negation, markup or combining
// sequences: a candidate is lossless even when the only safe key is the chunk.
fn split_document(text: &str) -> Vec<String> {
    if text.contains(['|', '\t', '\u{0060}', '“', '”', '"', '「', '」'])
        || text
            .lines()
            .any(|l| l.trim_start().starts_with(['-', '*', '•']))
    {
        return vec![];
    }
    let mut out = Vec::new();
    let mut start = 0;
    let mut boundary = false;
    for (index, ch) in text.char_indices() {
        if boundary && !ch.is_whitespace() {
            if matches!(ch,'\u{3400}'..='\u{9fff}'|'A'..='Z'|'a'..='z'|'0'..='9') {
                out.push(text[start..index].to_owned());
                start = index;
                if out.len() == MAX_PARTS {
                    return Vec::new();
                }
            }
            boundary = false;
        }
        if matches!(ch, '。' | '！' | '？') {
            boundary = true;
        } else if ch == '\n' && text[start..index].trim_start().starts_with('#') {
            // Retain the heading as its own range. Only an ATX heading,
            // never arbitrary line wrapping, can start a new clause here.
            let heading = text[start..index].trim_start();
            let body = heading.trim_start_matches('#');
            boundary = heading.len() - body.len() <= 6
                && body.starts_with(' ')
                && !body.trim().is_empty()
                && !body.contains('\n');
        }
    }
    // A chunk can end halfway through a sentence or even a word. The
    // controller checks both neighbors before joining these exact ranges.
    // An unfinished edge alone conveys no right to highlight a substring.
    out.push(text[start..].to_owned());
    out
}

struct Candidate {
    item: Value,
    row: Value,
    parts: Vec<String>,
    keys: Vec<String>,
    canonical: String,
}

impl Candidate {
    fn parse(root: &Value, row: &Value, read: bool, ordinal: usize) -> Option<Self> {
        let kb = identifier(
            &row[if read {
                "knowledge_base"
            } else {
                "knowledge_base_id"
            }],
        )?;
        let doc = identifier(&row["knowledge_id"])?;
        if read && (root["knowledge_base_id"] != kb || root["knowledge_id"] != doc) {
            return None;
        }
        let faq = match row["chunk_type"].as_str()? {
            "faq" => true,
            "text" => false,
            _ => return None,
        };
        let id = identifier(&row[if faq { "faq_id" } else { "chunk_id" }])?;
        if !row[if faq { "chunk_id" } else { "faq_id" }].is_null() {
            return None;
        }
        let mut item = json!({"ordinal":ordinal,"kbId":kb,"knowledgeId":doc,"chunkId":id,
            "kind":if faq{"faq"}else{"document"},"contentProfile":if faq{"faq-v1"}else{"text-v1"}});
        let mut model =
            json!({"knowledge_base_id":kb,"knowledge_id":doc,"chunk_type":row["chunk_type"]});
        model[if faq { "faq_id" } else { "chunk_id" }] = json!(id);
        if let Some(index) = row[if faq { "index" } else { "chunk_index" }].as_u64() {
            model["chunk_index"] = json!(index);
        }
        if let Some(title) = row["knowledge_title"]
            .as_str()
            .or_else(|| root["knowledge_title"].as_str())
        {
            model["knowledge_title"] = json!(title.chars().take(256).collect::<String>());
        }
        if let Some(role) = row["role"]
            .as_str()
            .filter(|r| matches!(*r, "focus" | "match" | "context_before" | "context_after"))
        {
            model["role"] = json!(role);
        }
        let (canonical, parts) = if faq {
            let (question, answers) = canonical_faq(row, read)?;
            item["answerLengths"] = json!(answers.iter().map(|s| width(s)).collect::<Vec<_>>());
            let canonical = serde_json::to_string(&(&question, &answers)).ok()?;
            model["faq_question"] = json!(question);
            (canonical, answers)
        } else {
            let content = normalize(row["content"].as_str()?);
            if content.trim().is_empty() || content.trim_start().starts_with("![") {
                return None;
            }
            let parts = split_document(&content);
            (content, parts)
        };
        if canonical.len() > MAX_BODY || canonical.contains("[redacted]") {
            return None;
        }
        item["lengthUtf16"] = json!(width(&canonical));
        item["contentDigest"] = json!(format!("{:x}", Sha256::digest(canonical.as_bytes())));
        let mut result = Self {
            item,
            row: model,
            parts,
            canonical,
            keys: Vec::new(),
        };
        if (1..=MAX_PARTS).contains(&result.parts.len()) {
            let mut offset = 0;
            let ranges: Vec<_> = result
                .parts
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let end = width(text);
                    if faq {
                        json!({"part":i,"field":"answer","answerIndex":i,"start":0,"end":end})
                    } else {
                        offset += end;
                        json!({"part":i,"field":"text","start":offset-end,"end":offset})
                    }
                })
                .collect();
            result.item["parts"] = json!(ranges);
        } else {
            result.whole();
        }
        Some(result)
    }

    fn whole(&mut self) {
        self.parts = vec![self.canonical.clone()];
        self.item["parts"] = json!([{"part":0,"field":"chunk"}]);
        if let Some(row) = self.row.as_object_mut() {
            row.remove("faq_question");
        }
    }

    fn confirm(&mut self, ack: &Value, seen: &mut BTreeSet<String>) -> Option<()> {
        let ordinal = &self.item["ordinal"];
        let mut grants = ack["items"]
            .as_array()?
            .iter()
            .filter(|a| a["ordinal"] == *ordinal);
        let parts = grants.next()?["parts"].as_array()?;
        if grants.next().is_some() || parts.len() != self.parts.len() {
            return None;
        }
        let mut evidence = Vec::new();
        for (i, (part, text)) in parts.iter().zip(&self.parts).enumerate() {
            let key = part["key"].as_str()?;
            if part["part"] != i || !valid_key(key) || !seen.insert(key.into()) {
                return None;
            }
            self.keys.push(key.to_owned());
            evidence.push(json!({"evidence_key":key,"text":text}));
        }
        self.row["evidence"] = json!(evidence);
        if let Some(data) = ack["applicability"]
            .as_array()
            .and_then(|list| list.iter().find(|a| a["ordinal"] == *ordinal))
        {
            self.row["applicability"] = data.clone();
        }
        Some(())
    }
}

pub(super) struct Page {
    pub(super) marker: String,
    coverage: Value,
    rows: Vec<Candidate>,
    receipt: String,
}

fn count(v: &Value) -> usize {
    v.as_array().map_or_else(
        || {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(usize::from(v == true))
        },
        Vec::len,
    )
}

impl Page {
    pub(super) fn parse(value: &Value, tool: &str, query: bool) -> Option<Self> {
        let read = tool == "read_document";
        let source = value[if read { "chunks" } else { "results" }].as_array()?;
        let sequential = read
            && !query
            && value["offset"].is_u64()
            && value["focus_chunk_id"].is_null()
            && value["query"].is_null();
        let omitted = count(&value["omitted_for_budget"]);
        let rejected = count(&value["rerank_rejected"]);
        let fallback = count(&value["mode_fallbacks"]) > 0;
        let truncated = value["truncated"] == true;
        let inconsistent = if read {
            value["fetched_chunks"] != source.len()
                || !value["total_chunks"].is_u64()
                || (sequential && source.is_empty() && value["total_chunks"] != 0)
        } else {
            source.is_empty() && value["count"] != 0
                || value["count"].is_u64() && value["count"] != source.len()
        };
        let mut coverage = json!({"readMode":if sequential{"sequential"}else if read{"query"}else{"search"},
            "partial":inconsistent || omitted>0 || rejected>0 || fallback || truncated || count(&value["partial_failures"])>0,
            "modeFallback":fallback,"truncated":truncated,"omitted":omitted,"rerankRejected":rejected});
        for field in ["mode_fallbacks", "partial_failures"] {
            // Keep bounded scope hints. Failure bodies and upstream URLs are
            // never provider inputs; the count still reports an omitted scope.
            if let Some(entries) = value[field].as_array().filter(|a| !a.is_empty()) {
                coverage["partial"] = json!(true);
                let ids: Vec<_> = entries
                    .iter()
                    .filter_map(|e| identifier(&e["knowledge_base_id"]))
                    .take(8)
                    .collect();
                if !ids.is_empty() {
                    coverage[if field == "partial_failures" {
                        "failedLibraries"
                    } else {
                        "fallbackLibraries"
                    }] = json!(ids);
                }
            }
        }
        if read {
            for (source, key) in [
                ("total_chunks", "totalChunks"),
                ("next_offset", "upstreamNextOffset"),
                ("offset", "offset"),
            ] {
                if let Some(n) = value[source].as_u64() {
                    coverage[key] = json!(n);
                }
            }
            coverage["fetchedChunks"] = json!(source.len());
        }
        let mut rows = Vec::new();
        let mut receipt_bytes = 1024;
        let mut body_bytes = 1024;
        for (i, row) in source.iter().take(MAX_ROWS).enumerate() {
            let Some(mut candidate) = Candidate::parse(value, row, read, i) else {
                coverage["partial"] = json!(true);
                if sequential {
                    break;
                }
                continue;
            };
            let mut bytes = candidate.item.to_string().len() + 1;
            if receipt_bytes + bytes > MAX_RECEIPT - 512
                || body_bytes + candidate.canonical.len() + candidate.row.to_string().len() + 512
                    > MAX_BODY
            {
                candidate.whole();
                bytes = candidate.item.to_string().len() + 1;
            }
            let body = candidate.row.to_string().len()
                + json!(candidate.parts).to_string().len()
                + candidate.parts.len() * 64;
            if receipt_bytes + bytes > MAX_RECEIPT - 512 || body_bytes + body > MAX_BODY {
                coverage["truncated"] = json!(true);
                if sequential {
                    break;
                }
                continue;
            }
            rows.push(candidate);
            receipt_bytes += bytes;
            body_bytes += body;
        }
        if source.len() != rows.len() {
            coverage["partial"] = json!(true);
            coverage["omitted"] = json!(omitted + source.len() - rows.len());
            if source.len() > MAX_ROWS {
                coverage["truncated"] = json!(true);
            }
        }
        Some(Self {
            marker: String::new(),
            coverage,
            rows,
            receipt: String::new(),
        })
    }

    pub(super) fn encode(&self, params: &mut Value) {
        params["coverage"] = self.coverage.clone();
        params["items"] = json!(self.rows.iter().map(|r| &r.item).collect::<Vec<_>>());
    }

    pub(super) fn confirm(&mut self, ack: &Value) -> bool {
        let Some(receipt) = ack["receiptId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            return false;
        };
        if !matches!(ack["coverage"].as_str(), Some("hits" | "partial" | "empty"))
            || !ack["items"].is_array()
        {
            return false;
        }
        self.receipt = receipt.into();
        let mut seen = BTreeSet::new();
        let sequential = self.sequential();
        let mut stop = false;
        let before = self.rows.len();
        self.rows.retain_mut(|r| {
            if stop {
                return false;
            }
            let ok = r.confirm(ack, &mut seen).is_some();
            stop = sequential && !ok;
            ok
        });
        if ack["coverage"] == "partial" || before != self.rows.len() {
            self.coverage["partial"] = json!(true);
        }
        self.coverage["empty"] =
            json!(ack["coverage"] == "empty" && self.coverage["partial"] == false && before == 0);
        true
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }
    fn sequential(&self) -> bool {
        self.coverage["readMode"] == "sequential"
    }
    pub(super) fn additional_bytes(&self) -> usize {
        self.render(self.len())
            .len()
            .min(MAX_BODY)
            .saturating_sub(self.marker.len())
    }

    // History already paid for the marker. A zero-row page still has a
    // coverage envelope and possibly a cursor notice; it too must fit.
    pub(super) fn fitting(&self, budget: usize) -> Option<(usize, usize)> {
        let limit = budget.saturating_add(self.marker.len()).min(MAX_BODY);
        (0..=self.len()).rev().find_map(|count| {
            let bytes = self.render(count).len();
            (bytes <= limit).then_some((count, bytes.saturating_sub(self.marker.len())))
        })
    }

    pub(super) fn approved(&self, count: usize, keys: &BTreeSet<&str>) -> usize {
        self.rows
            .iter()
            .take(count)
            .take_while(|r| r.keys.iter().all(|k| keys.contains(k.as_str())))
            .count()
    }

    pub(super) fn expose(&self, count: usize) -> Value {
        let mut group = json!({"receiptId":self.receipt,"ordinals":self.rows.iter().take(count).map(|r|&r.item["ordinal"]).collect::<Vec<_>>()});
        if self.sequential() {
            group["visiblePrefix"] = json!(count);
        }
        group
    }

    pub(super) fn render(&self, count: usize) -> String {
        let mut coverage = self.coverage.clone();
        if count < self.len() {
            coverage["partial"] = json!(true);
            coverage["truncated"] = json!(true);
            coverage["omitted"] = json!(
                self.coverage["omitted"].as_u64().unwrap_or_default() + (self.len() - count) as u64
            );
        }
        let mut model = json!({"coverage":coverage,"results":self.rows.iter().take(count).map(|r|&r.row).collect::<Vec<_>>()});
        // The upstream cursor describes fetched rows, not rows the model saw.
        let upstream = model["coverage"]
            .as_object_mut()
            .and_then(|o| o.remove("upstreamNextOffset"));
        if self.sequential() {
            let next = self.coverage["offset"]
                .as_u64()
                .unwrap_or_default()
                .saturating_add(count as u64);
            if count == 0 && self.coverage["empty"] != true {
                model["notice"]=json!("No continuous prefix available. Narrow the request or stop and disclose the gap.");
            } else if count != 0
                && self.coverage["totalChunks"]
                    .as_u64()
                    .is_some_and(|total| next < total)
            {
                model["next_offset"] = json!(next);
            }
        } else if self.coverage["readMode"] == "query"
            && (self.coverage["fetchedChunks"] != count
                || self.coverage["omitted"] != 0
                || self.coverage["truncated"] == true)
        {
            model["notice"] =
                json!("Matching rows omitted. Read sequentially before claiming coverage.");
        } else if let Some(next) = upstream {
            model["next_offset"] = next;
        }
        model.to_string()
    }
}
