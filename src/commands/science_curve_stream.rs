//! Decode the Engine's SSE data frames before measuring a response.
//! Network chunks are neither UTF-8 boundaries nor token boundaries.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Only the reproducible, single-pass text path qualifies here. The Engine
/// omits unused bindings (memory, delta, mounted adapters, drafter, etc.).
/// Additional bindings require a different protocol. Never persist their
/// private names or session contents in this receipt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TextRun {
    pub identity_sha256: String,
    pub input_ids_sha256: String,
    pub output_ids_sha256: String,
    pub sampling_sha256: String,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    pub rounds: u64,
    pub unhashed_input: bool,
    pub temperature: Option<f64>,
    #[serde(default)]
    pub runtime_state: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Served {
    pub checkpoint_sha256: String,
    pub binary_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Controls {
    pub backend: String,
    pub attention_mode: String,
    pub generation_mode: String,
    pub speculative_rounds: u64,
    pub passes_requested: u64,
    pub passes_selected: u64,
    pub passes_executed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Execution {
    pub controls: Controls,
    pub draft_tokens: u64,
    pub reasoning_budget: Option<u64>,
    pub run: TextRun,
    pub engine: Served,
}

impl Execution {
    fn read(chunk: &Value) -> Option<Self> {
        let mut record = chunk["usage"]["run"].clone();
        // A loaded drafter may be present even on serial requests. The
        // execution counters tell us whether it actually ran.
        record.as_object_mut()?.remove("drafter");
        let run: TextRun = serde_json::from_value(record).ok()?;
        let controls = serde_json::from_value(chunk["usage"]["execution"].clone()).ok()?;
        let draft_tokens = chunk["usage"]["draft_tokens"].as_u64()?;
        let engine = serde_json::from_value(chunk["served_identity"]["engine"].clone()).ok()?;
        if !run.runtime_state.is_empty()
            || run.rounds != 1
            || run.unhashed_input
            || chunk["usage"]["prompt_tokens"] != run.prompt_tokens
            || chunk["usage"]["completion_tokens"] != run.output_tokens
            || !chunk["x_hanzo_memory_usage"].is_null()
        {
            return None;
        }
        Some(Self {
            run,
            engine,
            controls,
            draft_tokens,
            reasoning_budget: serde_json::from_value(chunk["usage"]["reasoning_budget"].clone())
                .ok()?,
        })
    }
}

#[derive(Default)]
pub(super) struct Completion {
    pending: Vec<u8>,
    pub id: Option<String>,
    pub model: Option<String>,
    pub answer: String,
    pub usage: Option<u64>,
    pub execution: Option<Execution>,
    pub identity: Option<String>,
    stopped: bool,
    missing_id: bool,
    pub done: bool,
}

impl Completion {
    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(pos) = self.pending[start..].iter().position(|&b| b == b'\n') {
            let end = start + pos;
            let line = std::str::from_utf8(&self.pending[start..end])
                .context("invalid UTF-8 in engine stream")?
                .trim_end_matches('\r');
            start = end + 1;
            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            ensure!(!self.done, "data after engine stream completion");
            if data == "[DONE]" {
                self.done = true;
                continue;
            }
            ensure!(self.usage.is_none(), "data after terminal engine usage");
            let chunk: Value = serde_json::from_str(data).context("invalid engine stream event")?;
            ensure!(
                chunk.is_object() && chunk["error"].is_null(),
                "engine stream returned an error"
            );
            if !chunk["model"].is_null() {
                let model = chunk["model"]
                    .as_str()
                    .filter(|m| !m.trim().is_empty())
                    .context("invalid served model")?;
                ensure!(
                    self.model.as_deref().is_none_or(|m| m == model),
                    "mixed served models"
                );
                self.model.get_or_insert_with(|| model.to_owned());
            }
            if !chunk["id"].is_null() {
                let id = chunk["id"]
                    .as_str()
                    .filter(|s| !s.is_empty() && *s == s.trim())
                    .context("invalid engine request ID")?;
                ensure!(
                    self.id.as_deref().is_none_or(|old| old == id),
                    "mixed response IDs in engine stream"
                );
                self.id.get_or_insert_with(|| id.into());
            } else {
                self.missing_id = true;
            }
            if !chunk["usage"].is_null() {
                let count = chunk["usage"]["completion_tokens"]
                    .as_u64()
                    .context("engine usage missing completion_tokens")?;
                self.usage = Some(count);
                ensure!(
                    chunk["choices"].as_array().is_some_and(Vec::is_empty),
                    "usage must be a separate terminal chunk"
                );
                // Text-only streams carry a usage count. If the engine
                // supplied execution evidence, require the full record.
                if !chunk["usage"]["run"].is_null()
                    || !chunk["usage"]["execution"].is_null()
                    || !chunk["served_identity"].is_null()
                    || !chunk["x_hanzo_memory_usage"].is_null()
                {
                    ensure!(
                        self.stopped && !self.missing_id,
                        "missing request binding for engine usage"
                    );
                    let evidence = Execution::read(&chunk)
                        .context("incomplete or inconsistent execution evidence")?;
                    self.identity = Some(evidence.run.identity_sha256.clone());
                    self.execution = Some(evidence);
                }
            }
            let choices = &chunk["choices"];
            let choices = choices.as_array().context("engine event missing choices")?;
            ensure!(choices.len() <= 1, "ambiguous engine response");
            let Some(choice) = choices.first() else {
                continue;
            };
            ensure!(
                choice["index"].is_null() || choice["index"] == 0,
                "unexpected engine choice"
            );
            ensure!(!self.stopped, "choice after generation finished");
            ensure!(
                choice.is_object()
                    && choice["text"].is_null()
                    && choice["delta"].is_object()
                    && choice["delta"]["tool_calls"].is_null()
                    && choice["delta"]["function_call"].is_null(),
                "unexpected non-text choice"
            );
            if !choice["finish_reason"].is_null() && choice["finish_reason"] != "stop" {
                bail!("incomplete or non-text engine response");
            }
            self.stopped = choice["finish_reason"] == "stop";
            // Never give credit for a draft answer in reasoning_content.
            let text = &choice["delta"]["content"];
            if !text.is_null() {
                self.answer
                    .push_str(text.as_str().context("non-text engine delta")?);
            }
        }
        self.pending.drain(..start);
        Ok(())
    }

    pub fn finish(&self) -> Result<u64> {
        ensure!(
            self.stopped && self.done && self.pending.iter().all(u8::is_ascii_whitespace),
            "incomplete engine event stream"
        );
        ensure!(
            !self.answer.trim().is_empty(),
            "engine returned no final answer"
        );
        self.usage
            .filter(|n| *n > 0)
            .context("missing measured completion token count")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_split_preserves_final_text_and_real_token_counter() -> Result<()> {
        let packet = concat!(
            ": keepalive\r\n\r\n",
            "data: {\"id\":\"one\",\"choices\":[{\"delta\":{\"reasoning_content\":\"discard\"}}]}\n\n",
            "data: {\"id\":\"one\",\"choices\":[{\"delta\":{\"content\":\"計算\"}}]}\r\n\r\n",
            "data: {\"id\":\"one\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"completion_tokens\":7}}\n\n",
            "data: [DONE]\n\n"
        ).as_bytes();
        for split in 0..=packet.len() {
            let mut response = Completion::default();
            response.push(&packet[..split])?;
            response.push(&packet[split..])?;
            assert_eq!(response.finish()?, 7);
            assert_eq!(response.answer, "計算");
            assert!(response.execution.is_none());
        }
        Ok(())
    }

    #[test]
    fn damaged_or_incomplete_streams_never_score() {
        const FIRST: &str =
            "data: {\"id\":\"one\",\"choices\":[{\"delta\":{\"content\":\"7\"}}]}\n\n";
        const USAGE: &str = "data: {\"choices\":[],\"usage\":{\"completion_tokens\":1}}\n\n";
        const END: &str = "data: [DONE]\n\n";
        let decode = |parts: &[&str]| -> Result<u64> {
            let mut response = Completion::default();
            for p in parts {
                response.push(p.as_bytes())?;
            }
            response.finish()
        };
        const STOP: &str =
            "data: {\"id\":\"one\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        const BAD_USAGE: &str = "data: {\"id\":\"one\",\"choices\":[],\"usage\":{\"completion_tokens\":1,\"run\":{\"output_tokens\":2}}}\n\n";
        const TEXT: &str = "data: {\"id\":\"one\",\"choices\":[{\"text\":\"7\",\"delta\":{\"content\":null}}]}\n\n";
        for parts in [
            vec![FIRST, STOP, BAD_USAGE, END],
            vec![TEXT, STOP, USAGE, END],
            vec![FIRST, USAGE, END],
            vec![FIRST, USAGE],
            vec![FIRST, END],
            vec![FIRST, USAGE, END, "data: "],
            vec![FIRST, USAGE, END, END],
            vec![FIRST, USAGE, USAGE, END],
            vec![FIRST, USAGE, FIRST, END],
            vec![FIRST, "data: {\"error\":{}}\n", USAGE, END],
            vec![FIRST, "data: not-json\n", USAGE, END],
            vec![FIRST, "data: {\"id\":\"two\",\"choices\":[]}\n", USAGE, END],
            vec![
                FIRST,
                "data: {\"choices\":[{\"finish_reason\":\"length\"}]}\n",
                USAGE,
                END,
            ],
            vec![
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"7\"}}]}\n",
                USAGE,
                END,
            ],
        ] {
            assert!(decode(&parts).is_err());
        }
        assert!(Completion::default().push(b"data: \xff\n").is_err());
    }
}
