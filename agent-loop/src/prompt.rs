// SPDX-License-Identifier: MIT
use std::borrow::Cow;
use std::collections::HashMap;
use std::iter::Iterator;

use bytes::Buf;
#[cfg(target_arch = "wasm32")]
use bytes::Bytes;
use futures_util::StreamExt;

use log::{info, trace, warn};
use sse_core::{SseEvent, SseStream, SseStreamError};
use web_time::Instant;

use crate::error::Error;
use crate::{
  AgentMessageChunk, AgentToolDescriptor, AgentUsage, Conversation, ConversationMessage,
  FinishReason, Loggable, OpenAiCompatible, OpenAiChatCompletionChunk, OpenAiChatCompletionRequest,
  OpenAiMessage, OpenAiReasoningConfig, OpenAiRole, OpenAiStreamOptions, ToolCall, Toolset,
};

/// Agentic loop configuration.
///
/// [AgentLoop::run] receives a `ctx: C` argument that must be cloneable.
/// Every immutable borrow is cloneable. Mutable borrows are not, and are
/// deliberately not supported in order to enable parallel tool execution
/// in a future update. If you must share state between tools, prefer to
/// use [tokio::sync::RwLock].
///
/// **Note** that [AgentLoop::subagents] is currently an unused placeholder.
pub struct AgentLoop<C: Clone = ()> {
  pub max_steps: u8,
  pub persona: Option<String>,
  /// If set, max number of turns that will retain tool use history so the
  /// agent sees what they've just done. One turn includes all assistant
  /// messages in between two user prompts (counting the yet missing next
  /// user prompt as the very first).
  pub retain_tool_history: Option<usize>,
  /// Reasoning request configuration, forwarded to the LLM endpoint as the
  /// unified (OpenRouter-style) `reasoning` parameter. `None` disables it.
  pub reasoning: Option<OpenAiReasoningConfig>,
  pub tools: HashMap<String, Toolset<C>>,
  /// Subagents that this agent may invoke. PLACEHOLDER.
  pub subagents: HashMap<String, AgentLoop<C>>,
}

impl<C: Clone> AgentLoop<C> {
  pub fn with_max_steps(self, max_steps: u8) -> Self {
    Self { max_steps, ..self }
  }

  pub fn with_persona(self, persona: String) -> Self {
    Self {
      persona: Some(persona),
      ..self
    }
  }

  pub fn with_retain_tool_history(self, retain_tool_history: Option<usize>) -> Self {
    Self {
      retain_tool_history,
      ..self
    }
  }

  pub fn with_reasoning(self, reasoning: Option<OpenAiReasoningConfig>) -> Self {
    Self { reasoning, ..self }
  }

  pub fn with_toolsets(self, toolsets: impl Iterator<Item = Toolset<C>>) -> Self {
    Self {
      tools: toolsets.map(|ts| (ts.name().to_string(), ts)).collect(),
      ..self
    }
  }

  pub fn with_subagents(self, subagents: impl Iterator<Item = (String, AgentLoop<C>)>) -> Self {
    Self {
      subagents: subagents.collect(),
      ..self
    }
  }

  pub async fn run(&mut self, driver: &mut impl AgentLoopDriver<C>) -> Result<AgentLoopResponse, Error> {
    let mut msgs = self.strip_tool_history(driver.conversation_mut().as_openai_msgs());

    let descriptors: Vec<AgentToolDescriptor> =
      self.tools.values().flat_map(|ts| ts.tools()).collect();

    let mut last_step = self.max_steps;
    let mut total_usage = AgentUsage::default();
    let mut last_step_usage = AgentUsage::default();
    for step in 0..self.max_steps {
      driver.begin_iteration(step).await?;
      let headers = driver.additional_headers(step).collect::<Vec<_>>();
      let (response, usage) = prompt(
        &driver.model(),
        &descriptors,
        msgs.clone(),
        self.reasoning.clone(),
        &headers,
        |chunk| driver.handle_chunk(chunk),
      )
      .await?;
      total_usage += usage.clone();
      last_step_usage = usage;

      let tool_calls = response.tool_calls();

      driver.conversation_mut().push(response.clone());
      msgs.push(response.into());

      if tool_calls.is_empty() {
        last_step = step;
        break;
      }

      for tc in tool_calls {
        // Tool names are namespaced `<toolset>--<tool>`; the toolset's own
        // `handle` expects the bare tool name (see the trait contract).
        let (ts_name, bare_name) = match tc.name.split_once("--") {
          Some((ts_name, bare_name)) => (ts_name, bare_name),
          None => (tc.name.as_str(), tc.name.as_str()),
        };
        let response = match self.tools.get_mut(ts_name) {
          Some(ts) => {
            let res = ts
              .handle(
                driver.tool_context(ts, &tc.name)
                  .map_err(|e| Error::External(format!("{e}")))?,
                bare_name,
                tc.arguments,
              )
              .await;
            trace!("Agent called tool {} with result: {}", tc.name, res);
            res
          }
          None => {
            info!("Agent called unknown tool {}", tc.name);
            format!("Error: Unknown tool {}", tc.name)
          }
        };

        let response = ConversationMessage::tool(tc.id, response);
        driver.conversation_mut().push(response.clone());
        msgs.push(response.into());
        driver.end_iteration(step).await?;
      }
    }

    Ok(AgentLoopResponse {
      steps: last_step,
      usage: total_usage,
      last_step: last_step_usage,
    })
  }

  pub fn strip_tool_history(&self, msgs: Vec<OpenAiMessage>) -> Vec<OpenAiMessage> {
    let Some(retain) = self.retain_tool_history else { return msgs };

    // Turns start at each user prompt (a leading assistant block whose
    // opening user prompt is still missing counts as its own turn).
    let retain_msgs: usize = msgs
      .chunk_by(|_, msg2| !matches!(msg2.role, OpenAiRole::User))
      .rev()
      .take(retain)
      .map(|chunk| chunk.len())
      .sum();
    let strip_until = msgs.len() - retain_msgs;

    msgs
      .into_iter()
      .enumerate()
      .filter(|(i, msg)| *i >= strip_until || !matches!(msg.role, OpenAiRole::Tool))
      .map(|(i, mut msg)| {
        if i < strip_until {
          msg.tool_calls = None;
        }
        msg
      })
      .collect()
  }
}

impl<C: Clone> Default for AgentLoop<C> {
  fn default() -> Self {
    Self {
      max_steps: 20,
      persona: None,
      retain_tool_history: None,
      reasoning: None,
      tools: Default::default(),
      subagents: Default::default(),
    }
  }
}

#[derive(Debug, Clone)]
pub struct AgentLoopResponse {
  pub steps: u8,
  pub usage: AgentUsage,
  /// Usage of the final LLM call alone. Its `input_tokens` reflect the
  /// full prompt of the last request — i.e. how much of the model's
  /// context window the conversation was actually filling.
  pub last_step: AgentUsage,
}

/// Provides the [AgentLoop::run] method with various dynamic instructions & callbacks.
pub trait AgentLoopDriver<Ctx: Clone> {
  /// Called at the start of an [AgentLoop::run] iteration. Useful for e.g.
  /// rebuilding context in order to reflect changes from the last tool calls.
  #[allow(unused)]
  fn begin_iteration(&mut self, step: u8) -> impl Future<Output = anyhow::Result<()>> {
    async { Ok(()) }
  }

  /// Called at the end of an [AgentLoop::run] iteration.
  #[allow(unused)]
  fn end_iteration(&mut self, step: u8) -> impl Future<Output = anyhow::Result<()>> {
    async { Ok(()) }
  }

  /// Get the model to use for this [AgentLoop::run] call.
  fn model(&self) -> impl OpenAiCompatible;

  /// Get a mutable [Conversation]. During the [AgentLoop::run] call, the procedure
  /// pushes AI responses & tool results to this conversation.
  fn conversation_mut(&self) -> &mut Conversation;

  /// Produce the context for the given tool call.
  fn tool_context(&self, toolset: &Toolset<Ctx>, tool: &str) -> Result<Ctx, anyhow::Error>;

  /// Handle an incoming [AgentMessageChunk] as part of a streamed response.
  /// Default implementation simply ignores the chunk.
  #[allow(unused)]
  fn handle_chunk(&self, chunk: AgentMessageChunk) -> impl Future<Output = anyhow::Result<()>> {
    async { Ok(()) }
  }

  /// Additional headers to attach to the request at the given iteration.
  #[allow(unused)]
  fn additional_headers(&self, step: u8) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
    std::iter::empty()
  }
}

/// Request a single prompt from the LLM endpoint. Does not handle
/// or resolve tool calls, and uses MPSC for SSE events.
pub async fn prompt(
  model: &impl OpenAiCompatible,
  tools: &[AgentToolDescriptor],
  messages: Vec<OpenAiMessage>,
  reasoning: Option<OpenAiReasoningConfig>,
  headers: &[(impl AsRef<str>, impl AsRef<str>)],
  chunk_handler: impl AsyncFn(AgentMessageChunk) -> anyhow::Result<()>,
) -> Result<(ConversationMessage, AgentUsage), Error> {
  let request = OpenAiChatCompletionRequest {
    model: model.model().to_string(),
    messages,
    stream: true,
    stream_options: Some(OpenAiStreamOptions {
      include_usage: true,
    }),
    tools: if tools.is_empty() {
      None
    } else {
      Some(tools.iter().map(|t| t.to_schema()).collect())
    },
    reasoning,
  };

  let url = format!("{}/chat/completions", model.base_url().trim_end_matches('/'));

  // Native reqwest streams the body via hyper. On wasm, reqwest's `stream`
  // feature is a no-op (`bytes_stream` does not exist), so the request is
  // issued as a raw browser `fetch` and the body's `ReadableStream` is
  // unwrapped manually — see `fetch_stream`.
  #[cfg(not(target_arch = "wasm32"))]
  let stream = {
    let client = reqwest::Client::new();

    let send = async |token: Option<Cow<str>>| {
      let mut req = client.post(&url).json(&request);
      if let Some(bearer) = token {
        req = req.header("Authorization", format!("Bearer {}", bearer));
      }
      for (name, value) in headers {
        req = req.header(name.as_ref(), value.as_ref());
      }
      req.send().await
    };

    let response = send(model.auth()).await?;

    let response = match response.status().as_u16() {
      401 => send(
        model.refresh_auth().await?
      ).await?,
      _ => response,
    };

    if !response.status().is_success() {
      return Err(Error::status(response).await);
    }

    response
      .bytes_stream()
      .map(|chunk| chunk.map_err(Error::from))
  };
  #[cfg(target_arch = "wasm32")]
  let stream = {
    let body = serde_json::to_string(&request)?;
    fetch_stream(&url, model, &body, headers).await?
  };
  consume_sse(stream, chunk_handler).await
}

/// Consume an SSE byte stream of OpenAI chat-completion chunks, forwarding
/// content, reasoning, tool-call and finish events to `sender`, and return
/// the accumulated assistant message plus usage.
///
/// Event framing is delegated to [sse_core::SseStream]; everything above
/// the frame layer (OpenAI chunk semantics, usage, `[DONE]`) stays here.
///
/// Target-independent: the transport (native reqwest vs browser fetch) is
/// resolved by the caller, so this runs — and is tested — on all targets.
async fn consume_sse<S>(
  stream: S,
  sender: impl AsyncFn(AgentMessageChunk) -> anyhow::Result<()>,
) -> Result<(ConversationMessage, AgentUsage), Error>
where
  S: futures_util::TryStream<Error = Error> + Unpin,
  S::Ok: Buf,
{
  let start = Instant::now();
  let mut done_sent = false;
  let mut content_acc = String::new();
  let mut tool_calls_acc: Vec<ToolCall> = Vec::new();
  let mut usage = AgentUsage::default();

  let mut stream = SseStream::new(stream);
  while let Some(event) = stream.next().await {
    let data = match event {
      Ok(SseEvent::Message(msg)) => msg.data,
      Ok(SseEvent::Retry(_)) => continue,
      Err(SseStreamError::Inner(err)) => return Err(err),
      Err(SseStreamError::PayloadTooLarge(err)) => {
        warn!("Skipping oversized SSE event: {err}");
        continue;
      }
    };

    if data == "[DONE]" {
      if !done_sent {
        sender(AgentMessageChunk::Done {
          reason: FinishReason::Stop,
        }).await.log_warn(None);
      }
      break;
    }

    let parsed: OpenAiChatCompletionChunk = match serde_json::from_str(&data) {
      Ok(v) => v,
      Err(e) => {
        warn!("Failed to parse completion chunk: {e}");
        continue;
      }
    };

    // The terminal usage chunk (`include_usage: true`) arrives with an
    // empty `choices` array — only look at a choice if there is one.
    let choice = parsed.choices.first();

    if let Some(delta) = choice.map(|choice| &choice.delta) {
      if let Some(content) = &delta.content {
        content_acc.push_str(content);
        sender(AgentMessageChunk::Content {
          text: content.clone(),
        }).await.log_warn(None);
      }

      if let Some(text) = delta.reasoning() {
        if !text.is_empty() {
          sender(AgentMessageChunk::Reasoning { text: text.clone() })
            .await.log_warn(None);
        }
      }

      for tc in &delta.tool_calls {
        if let Some(id) = &tc.id {
          let name = tc.function.name.clone().unwrap_or_default();
          sender(AgentMessageChunk::ToolCallStart {
            index: tc.index,
            id: id.clone(),
            name: name.clone(),
          }).await.log_warn(None);
          while tool_calls_acc.len() <= tc.index {
            tool_calls_acc.push(Default::default());
          }
          tool_calls_acc[tc.index] = ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: "".to_string(),
          };
        }

        if let Some(args) = &tc.function.arguments {
          if tool_calls_acc.len() > tc.index {
            tool_calls_acc[tc.index].arguments.push_str(args);
          }
          if !args.is_empty() {
            sender(AgentMessageChunk::ToolCallArgs {
              index: tc.index,
              args: args.clone(),
            }).await.log_warn(None);
          }
        }
      }
    }

    if let Some(reason) = choice.and_then(|choice| choice.finish_reason.as_ref()) {
      if !done_sent {
        done_sent = true;
        let finish = match reason.as_str() {
          "stop" => FinishReason::Stop,
          "length" => FinishReason::Length,
          "tool_calls" => FinishReason::ToolCalls,
          "content_filter" => FinishReason::ContentFilter,
          _ => FinishReason::Stop,
        };
        sender(AgentMessageChunk::Done { reason: finish })
          .await.log_warn(None);
      }
    }

    if let Some(u) = &parsed.usage {
      usage.input_tokens = u.prompt_tokens;
      usage.output_tokens = u.completion_tokens;
    }
  }

  usage.total_duration_ms = start.elapsed().as_millis() as u64;

  Ok((
    ConversationMessage::assistant(content_acc, tool_calls_acc),
    usage,
  ))
}

/// Issue the chat-completion request as a raw browser `fetch` and expose
/// the response body's `ReadableStream` as a byte-chunk stream. reqwest's
/// `stream` feature does not exist on wasm, so this bypasses it entirely.
#[cfg(target_arch = "wasm32")]
async fn fetch_stream(
  url: &str,
  model: &impl OpenAiCompatible,
  body: &str,
  headers: &[(impl AsRef<str>, impl AsRef<str>)],
) -> Result<std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, Error>>>>, Error> {
  use futures_util::stream;
  use wasm_bindgen::JsCast;

  let fetch = async |token: Option<&str>| -> Result<web_sys::Response, Error> {
    let header_map =
      web_sys::Headers::new().map_err(|_| Error::external("failed to create fetch headers"))?;
    header_map
      .set("Content-Type", "application/json")
      .map_err(|_| Error::external("failed to set Content-Type"))?;
    if let Some(bearer) = token {
      header_map
        .set("Authorization", &format!("Bearer {}", bearer))
        .map_err(|_| Error::external("failed to set Authorization"))?;
    }
    for (name, value) in headers {
      header_map
        .set(name.as_ref(), value.as_ref())
        .map_err(|_| Error::external("failed to set custom header"))?;
    }

    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_headers(&header_map.into());
    init.set_body(&wasm_bindgen::JsValue::from_str(body));

    let request = web_sys::Request::new_with_str_and_init(url, &init)
      .map_err(|_| Error::external("failed to create fetch request"))?;

    let window =
      web_sys::window().ok_or_else(|| Error::external("no global window object to fetch from"))?;
    let response = wasm_bindgen_futures::JsFuture::from(window.fetch_with_request(&request))
      .await
      .map_err(|err| Error::external(format!("fetch failed: {err:?}")))?;
    response
      .dyn_into()
      .map_err(|_| Error::external("fetch did not resolve to a Response"))
  };

  let response = fetch(model.auth().as_deref()).await?;
  let response = match response.status() {
    401 => fetch(model.refresh_auth().await?.as_deref()).await?,
    _ => response,
  };

  if !response.ok() {
    let status = response.status();
    let text = match response.text() {
      Ok(promise) => wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .ok()
        .and_then(|value| value.as_string())
        .unwrap_or_else(|| "unknown".to_string()),
      Err(_) => "unknown".to_string(),
    };
    return Err(Error::http(format!("{}: {}", status, text)));
  }

  let body_stream = response
    .body()
    .ok_or_else(|| Error::external("response has no body stream"))?;
  let reader: web_sys::ReadableStreamDefaultReader = body_stream
    .get_reader()
    .dyn_into()
    .map_err(|_| Error::external("failed to acquire the body stream reader"))?;

  Ok(Box::pin(stream::unfold(reader, |reader| async move {
    let chunk = wasm_bindgen_futures::JsFuture::from(reader.read())
      .await
      .ok()?;
    let done = js_sys::Reflect::get(&chunk, &wasm_bindgen::JsValue::from_str("done"))
      .ok()?
      .as_bool()?;
    if done {
      return None;
    }
    let value = js_sys::Reflect::get(&chunk, &wasm_bindgen::JsValue::from_str("value")).ok()?;
    let array = value.dyn_into::<js_sys::Uint8Array>().ok()?;
    Some((Ok(Bytes::from(array.to_vec())), reader))
  })))
}

/// Helper function for sending empty headers with a [prompt] request.
#[inline(always)]
pub fn empty_headers() -> Vec<(&'static str, &'static str)> {
  vec![]
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{OpenAiToolCall, OpenAiToolCallFunction};
  use bytes::Bytes;

  #[cfg(target_arch = "wasm32")]
  use wasm_bindgen_test::wasm_bindgen_test;

  /// Define a test on every target: `#[tokio::test]` on native platforms
  /// and `#[wasm_bindgen_test]` under wasm32 (execute the suite with
  /// `wasm-bindgen-test-runner` against Node or a browser).
  macro_rules! cross_test {
    ($(#[$meta:meta])* $name:ident $body:block) => {
      #[cfg(not(target_arch = "wasm32"))]
      $(#[$meta])*
      #[tokio::test]
      async fn $name() $body

      #[cfg(target_arch = "wasm32")]
      $(#[$meta])*
      #[wasm_bindgen_test]
      async fn $name() $body
    };
  }

  type SseChunk = Result<Vec<u8>, Error>;

  /// Feed raw byte chunks through the target-independent SSE consumer and
  /// collect every event it emitted alongside its final result.
  async fn consume(
    chunks: Vec<SseChunk>,
  ) -> (
    Vec<AgentMessageChunk>,
    Result<(ConversationMessage, AgentUsage), Error>,
  ) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let stream = futures_util::stream::iter(chunks).map(|chunk| chunk.map(Bytes::from));
    let result = consume_sse(stream, async move |chunk| {
      tx.send(chunk)
        .await
        .map_err(|err| anyhow::Error::msg(err.to_string()))
    })
    .await;
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
      events.push(event);
    }
    (events, result)
  }

  /// One SSE completion chunk with the given delta JSON and finish reason.
  fn sse_chunk(delta: &str, finish: Option<&str>) -> String {
    let finish = finish
      .map(|reason| format!("\"{reason}\""))
      .unwrap_or_else(|| "null".to_string());
    format!(
      "data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish}}}]}}\n\n",
    )
  }

  /// The terminal usage-only chunk that `include_usage: true` asks for.
  fn sse_usage_chunk(prompt_tokens: u64, completion_tokens: u64) -> String {
    format!(
      "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{prompt_tokens},\"completion_tokens\":{completion_tokens},\"total_tokens\":{}}}}}\n\n",
      prompt_tokens + completion_tokens,
    )
  }

  fn reason_label(reason: &FinishReason) -> &'static str {
    match reason {
      FinishReason::Stop => "stop",
      FinishReason::Length => "length",
      FinishReason::ToolCalls => "tool_calls",
      FinishReason::ContentFilter => "content_filter",
    }
  }

  /// Render events as comparable labels.
  fn event_labels(events: &[AgentMessageChunk]) -> Vec<String> {
    events
      .iter()
      .map(|event| match event {
        AgentMessageChunk::Content { text } => format!("content:{text}"),
        AgentMessageChunk::Reasoning { text } => format!("reasoning:{text}"),
        AgentMessageChunk::ToolCallStart { index, id, name } => {
          format!("start:{index}:{id}:{name}")
        }
        AgentMessageChunk::ToolCallArgs { index, args } => format!("args:{index}:{args}"),
        AgentMessageChunk::Done { reason } => format!("done:{}", reason_label(reason)),
      })
      .collect()
  }

  cross_test!(
    /// Content, reasoning and tool-call chunks stream through as events and
    /// accumulate onto the assistant message; the terminal usage-only chunk
    /// (empty `choices` — regression: it used to panic on the `choices[0]`
    /// index) is folded into the usage instead.
    sse_streams_content_reasoning_and_usage {
      let chunks = vec![
        Ok(sse_chunk(r#"{"role":"assistant","content":"Hel"}"#, None).into_bytes()),
        Ok(sse_chunk(r#"{"content":"lo"}"#, None).into_bytes()),
        Ok(sse_chunk(r#"{"reasoning_content":"hmm"}"#, None).into_bytes()),
        Ok(sse_usage_chunk(11, 7).into_bytes()),
        Ok(b"data: [DONE]\n\n".to_vec()),
      ];

      let (events, result) = consume(chunks).await;
      let (message, usage) = result.unwrap();
      let ConversationMessage::Assistant { content, tool_calls } = message else {
        panic!("expected an assistant message");
      };

      assert_eq!(
        event_labels(&events),
        ["content:Hel", "content:lo", "reasoning:hmm", "done:stop"],
      );
      assert_eq!(content, "Hello");
      assert!(tool_calls.is_empty());
      assert_eq!(usage.input_tokens, 11);
      assert_eq!(usage.output_tokens, 7);
    }
  );

  cross_test!(
    /// Tool-call deltas accumulate per index across argument fragments;
    /// empty argument strings emit no event.
    sse_accumulates_tool_calls_by_index {
      let chunks = vec![
        Ok(sse_chunk(r#"{"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"t0","type":"function","function":{"name":"probe--record","arguments":"{\"va"}}]}"#, None).into_bytes()),
        Ok(sse_chunk(r#"{"tool_calls":[{"index":1,"id":"t1","type":"function","function":{"name":"other--echo","arguments":""}}]}"#, None).into_bytes()),
        Ok(sse_chunk(r#"{"tool_calls":[{"index":0,"function":{"arguments":"lue\":\"hi\"}"}}]}"#, None).into_bytes()),
        Ok(sse_chunk(r#"{"tool_calls":[{"index":1,"function":{"arguments":"{\"x\":1}"}}]}"#, None).into_bytes()),
        Ok(sse_chunk("{}", Some("tool_calls")).into_bytes()),
        Ok(b"data: [DONE]\n\n".to_vec()),
      ];

      let (events, result) = consume(chunks).await;
      let (message, _) = result.unwrap();
      let ConversationMessage::Assistant { tool_calls, .. } = message else {
        panic!("expected an assistant message");
      };

      assert_eq!(
        event_labels(&events),
        [
          "start:0:t0:probe--record",
          "args:0:{\"va",
          "start:1:t1:other--echo",
          "args:0:lue\":\"hi\"}",
          "args:1:{\"x\":1}",
          "done:tool_calls",
        ],
      );

      assert_eq!(tool_calls.len(), 2);
      assert_eq!(tool_calls[0].id, "t0");
      assert_eq!(tool_calls[0].name, "probe--record");
      assert_eq!(tool_calls[0].arguments, r#"{"value":"hi"}"#);
      assert_eq!(tool_calls[1].id, "t1");
      assert_eq!(tool_calls[1].name, "other--echo");
      assert_eq!(tool_calls[1].arguments, r#"{"x":1}"#);
    }
  );

  cross_test!(
    /// Every documented finish reason maps onto its [FinishReason], unknown
    /// strings fall back to Stop, and a [DONE] sentinel following a finish
    /// reason does not duplicate the Done event.
    sse_maps_finish_reasons {
      for (reason, expected) in [
        ("stop", "stop"),
        ("length", "length"),
        ("tool_calls", "tool_calls"),
        ("content_filter", "content_filter"),
        ("something_new", "stop"),
      ] {
        let chunks = vec![
          Ok(sse_chunk("{}", Some(reason)).into_bytes()),
          Ok(b"data: [DONE]\n\n".to_vec()),
        ];

        let (events, result) = consume(chunks).await;
        result.unwrap();

        assert_eq!(event_labels(&events), [format!("done:{expected}")]);
      }
    }
  );

  cross_test!(
    /// Comment lines, other SSE fields and chunks with invalid JSON are
    /// skipped without killing the stream.
    sse_skips_noise_and_invalid_chunks {
      let chunks = vec![Ok(concat!(
        ": keepalive\n",
        "event: ping\n",
        "garbage\n",
        "\n",
        "data: {not json}\n",
        "\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n",
        "\n",
        "data: [DONE]\n",
        "\n",
      ).as_bytes().to_vec())];

      let (events, result) = consume(chunks).await;
      result.unwrap();

      assert_eq!(event_labels(&events), ["content:ok", "done:stop"]);
    }
  );

  cross_test!(
    /// Transport errors mid-stream surface to the caller.
    sse_surfaces_transport_errors {
      let chunks = vec![
        Ok(sse_chunk(r#"{"content":"partial"}"#, None).into_bytes()),
        Err(Error::external("connection reset")),
      ];

      let (events, result) = consume(chunks).await;

      assert_eq!(event_labels(&events), ["content:partial"]);
      assert!(matches!(result, Err(Error::External(msg)) if msg.contains("connection reset")));
    }
  );

  cross_test!(
    /// SSE lines split across multiple byte reads are reassembled.
    sse_reassembles_lines_split_across_reads {
      let body = format!(
        "{}data: [DONE]\n\n",
        sse_chunk(r#"{"content":"hey"}"#, None),
      );
      let bytes = body.into_bytes();
      let (head, rest) = bytes.split_at(24);
      let (middle, tail) = rest.split_at(rest.len() - 5);

      let (events, result) = consume(vec![
        Ok(head.to_vec()),
        Ok(middle.to_vec()),
        Ok(tail.to_vec()),
      ]).await;
      result.unwrap();

      assert_eq!(event_labels(&events), ["content:hey", "done:stop"]);
    }
  );
  cross_test!(
    /// `strip_tool_history` keeps the tool traffic of the most recent
    /// `retain_tool_history` turns and strips it from every older turn:
    /// tool results are dropped and assistant `tool_calls` cleared, while
    /// all other messages keep their order and text. `None` is a no-op,
    /// `Some(0)` strips everything, and a retain count larger than the
    /// number of turns keeps everything.
    strip_tool_history_retains_recent_turns {
      fn user(text: &str) -> OpenAiMessage {
        OpenAiMessage { role: OpenAiRole::User, content: text.to_string(), ..Default::default() }
      }
      fn assistant_with_tools(text: &str) -> OpenAiMessage {
        OpenAiMessage {
          role: OpenAiRole::Assistant,
          content: text.to_string(),
          tool_calls: Some(vec![OpenAiToolCall {
            id: "t0".to_string(),
            ty: "function".to_string(),
            function: OpenAiToolCallFunction {
              name: "probe--record".to_string(),
              arguments: "{}".to_string(),
            },
          }]),
          ..Default::default()
        }
      }
      fn tool_result() -> OpenAiMessage {
        OpenAiMessage {
          role: OpenAiRole::Tool,
          content: "result".to_string(),
          tool_call_id: Some("t0".to_string()),
          ..Default::default()
        }
      }
      fn assistant(text: &str) -> OpenAiMessage {
        OpenAiMessage { role: OpenAiRole::Assistant, content: text.to_string(), ..Default::default() }
      }

      // [U | A(tc), T, A] | [U | A(tc), T, A] — two complete turns.
      let msgs = vec![
        user("q0"), assistant_with_tools("a0"), tool_result(), assistant("done0"),
        user("q1"), assistant_with_tools("a1"), tool_result(), assistant("done1"),
      ];
      fn roles(out: &[OpenAiMessage]) -> Vec<(&'static str, &str)> {
        out.iter().map(|m| match m.role {
          OpenAiRole::User => ("user", m.content.as_str()),
          OpenAiRole::Assistant => (
            if m.tool_calls.is_some() { "asst+tc" } else { "asst" },
            m.content.as_str(),
          ),
          OpenAiRole::Tool => ("tool", m.content.as_str()),
          OpenAiRole::System => ("system", m.content.as_str()),
        }).collect()
      }
      fn strip(retain: Option<usize>, msgs: Vec<OpenAiMessage>) -> Vec<OpenAiMessage> {
        AgentLoop::<()>::default().with_retain_tool_history(retain).strip_tool_history(msgs)
      }

      // None: identity.
      assert_eq!(roles(&strip(None, msgs.clone())), roles(&msgs));

      // Some(0): every turn stripped — no tool results, no tool calls.
      assert_eq!(roles(&strip(Some(0), msgs.clone())), [
        ("user", "q0"), ("asst", "a0"), ("asst", "done0"),
        ("user", "q1"), ("asst", "a1"), ("asst", "done1"),
      ]);

      // Some(1): only the last turn keeps its tool traffic.
      assert_eq!(roles(&strip(Some(1), msgs.clone())), [
        ("user", "q0"), ("asst", "a0"), ("asst", "done0"),
        ("user", "q1"), ("asst+tc", "a1"), ("tool", "result"), ("asst", "done1"),
      ]);

      // Some(2) (and anything larger): nothing to strip.
      assert_eq!(roles(&strip(Some(2), msgs.clone())), roles(&msgs));

      // A turn is delimited by user prompts: a leading assistant block
      // (its opening user prompt is still missing) counts as its own turn.
      let leading = vec![
        assistant_with_tools("a0"), tool_result(), assistant("done0"),
        user("q1"), assistant_with_tools("a1"), tool_result(), assistant("done1"),
      ];
      assert_eq!(roles(&strip(Some(1), leading)), [
        ("asst", "a0"), ("asst", "done0"),
        ("user", "q1"), ("asst+tc", "a1"), ("tool", "result"), ("asst", "done1"),
      ]);
    }
  );
}

/// Networking-backed tests: a throwaway TCP server stands in for the
/// OpenAI endpoint, exercising the full native reqwest path. tokio's net
/// stack does not exist on wasm.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod network_tests {
  use super::*;
  use crate::{AgentToolset, OpenAiCompatibleConfig, toolset};
  use std::cell::UnsafeCell;
  use std::sync::{Arc, Mutex};

  #[derive(Default)]
  struct Probe {
    recorded: Arc<Mutex<Vec<String>>>,
  }

  #[toolset]
  impl AgentToolset<()> for Probe {
    /// Records the given value.
    /// @value Any value to record.
    async fn record(&self, _ctx: (), value: String) -> Result<String, anyhow::Error> {
      self.recorded.lock().unwrap().push(value);
      Ok("recorded".to_string())
    }
  }

  /// Model whose bearer token flips from `stale` to `fresh` on the first refresh.
  struct RefreshableModel {
    base_url: String,
    model: String,
    refreshed: std::sync::atomic::AtomicBool,
  }

  impl OpenAiCompatible for RefreshableModel {
    fn base_url(&self) -> Cow<'_, str> {
      Cow::Borrowed(&self.base_url)
    }

    fn model(&self) -> Cow<'_, str> {
      Cow::Borrowed(&self.model)
    }

    fn auth(&self) -> Option<Cow<'_, str>> {
      if self.refreshed.load(std::sync::atomic::Ordering::SeqCst) {
        Some(Cow::Borrowed("fresh"))
      } else {
        Some(Cow::Borrowed("stale"))
      }
    }

    async fn refresh_auth(&self) -> Result<Option<Cow<'_, str>>, Error> {
      self
        .refreshed
        .store(true, std::sync::atomic::Ordering::SeqCst);
      Ok(self.auth())
    }
  }

  /// Serve the given SSE bodies, one per incoming connection, in order.
  async fn serve_sse(bodies: Vec<String>) -> String {
    serve_sse_recording(bodies, None).await
  }

  /// Serve the given SSE bodies, one per incoming connection, in order.
  /// When `recorded` is given, each request's JSON body is appended to it.
  async fn serve_sse_recording(
    bodies: Vec<String>,
    recorded: Option<Arc<Mutex<Vec<String>>>>,
  ) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(bodies.into_iter()));
    tokio::spawn(async move {
      loop {
        let Some(body) = bodies.lock().unwrap().next() else {
          break;
        };
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut data: Vec<u8> = Vec::new();
        let mut buf = vec![0u8; 8192];
        let body_start = loop {
          let n = sock.read(&mut buf).await.unwrap();
          assert!(n > 0, "client closed before sending a request");
          data.extend_from_slice(&buf[..n]);
          let Some(head_end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
          };
          let content_length: usize = String::from_utf8_lossy(&data[..head_end])
            .lines()
            .find_map(|l| {
              l.to_ascii_lowercase()
                .strip_prefix("content-length:")?
                .trim()
                .parse()
                .ok()
            })
            .unwrap_or(0);
          if data.len() >= head_end + 4 + content_length {
            break head_end + 4;
          }
        };
        if let Some(recorded) = &recorded {
          recorded
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&data[body_start..]).to_string());
        }
        let response = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
          body.len(),
          body,
        );
        sock.write_all(response.as_bytes()).await.unwrap();
      }
    });
    format!("http://127.0.0.1:{port}/v1")
  }

  /// Serve full pre-rendered HTTP responses, one per incoming connection,
  /// in order. When `recorded` is given, each request's `Authorization`
  /// header value is appended to it.
  async fn serve_responses_recording_auth(
    responses: Vec<String>,
    recorded: Option<Arc<Mutex<Vec<Option<String>>>>>,
  ) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let responses = Arc::new(Mutex::new(responses.into_iter()));
    tokio::spawn(async move {
      loop {
        let Some(response) = responses.lock().unwrap().next() else {
          break;
        };
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut data: Vec<u8> = Vec::new();
        let mut buf = vec![0u8; 8192];
        let head_end = loop {
          let n = sock.read(&mut buf).await.unwrap();
          assert!(n > 0, "client closed before sending a request");
          data.extend_from_slice(&buf[..n]);
          let Some(head_end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
          };
          let content_length: usize = String::from_utf8_lossy(&data[..head_end])
            .lines()
            .find_map(|l| {
              l.to_ascii_lowercase()
                .strip_prefix("content-length:")?
                .trim()
                .parse()
                .ok()
            })
            .unwrap_or(0);
          if data.len() >= head_end + 4 + content_length {
            break head_end;
          }
        };
        if let Some(recorded) = &recorded {
          let auth = String::from_utf8_lossy(&data[..head_end])
            .lines()
            .find_map(|l| {
              let (name, value) = l.split_once(':')?;
              if !name.eq_ignore_ascii_case("authorization") {
                return None;
              }
              Some(value.trim().to_string())
            });
          recorded.lock().unwrap().push(auth);
        }
        sock.write_all(response.as_bytes()).await.unwrap();
      }
    });
    format!("http://127.0.0.1:{port}/v1")
  }

  /// Test driver wiring [AgentLoop::run] to a fixed model, an owned
  /// conversation and a chunk channel. The conversation lives in an
  /// `UnsafeCell` because [AgentLoopDriver::conversation_mut] hands out
  /// `&mut` from `&self`; the loop never holds two such borrows at once.
  struct LoopDriver {
    model: OpenAiCompatibleConfig,
    conversation: UnsafeCell<Conversation>,
    stream_tx: tokio::sync::mpsc::Sender<AgentMessageChunk>,
  }

  impl AgentLoopDriver<()> for LoopDriver {
    fn model(&self) -> impl OpenAiCompatible {
      self.model.clone()
    }

    fn conversation_mut(&self) -> &mut Conversation {
      // SAFETY: single-threaded test; `run` borrows the conversation
      // transiently, one statement at a time.
      unsafe { &mut *self.conversation.get() }
    }

    fn tool_context(&self, _toolset: &Toolset<()>, _tool: &str) -> Result<(), anyhow::Error> {
      Ok(())
    }

    fn handle_chunk(&self, chunk: AgentMessageChunk) -> impl Future<Output = anyhow::Result<()>> {
      async move {
        self
          .stream_tx
          .send(chunk)
          .await
          .map_err(|err| anyhow::Error::msg(err.to_string()))
      }
    }
  }

  /// Regression: `AgentLoop::run` dispatched the full namespaced tool name
  /// (`probe--record`) into the toolset's `handle`, whose arms match bare
  /// tool names only — every tool call came back "Error: unknown tool".
  #[tokio::test]
  async fn run_dispatches_namespaced_tool_calls() {
    let tool_call_body = concat!(
      "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null,",
      "\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"type\":\"function\",\"function\":",
      "{\"name\":\"probe--record\",\"arguments\":\"{\\\"value\\\":\\\"hello\\\"}\"}}]},",
      "\"finish_reason\":null}]}\n\n",
      "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
      "data: [DONE]\n\n",
    );
    let final_body = concat!(
      "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
      "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
      "data: [DONE]\n\n",
    );
    let base_url = serve_sse(vec![tool_call_body.to_string(), final_body.to_string()]).await;

    let probe = Probe::default();
    let recorded = probe.recorded.clone();
    let model = OpenAiCompatibleConfig {
      base_url,
      api_key: String::new(),
      model: "test".to_string(),
    };
    let mut agent_loop =
      AgentLoop::default().with_toolsets([Toolset::Immutable(Box::new(probe))].into_iter());

    let mut conversation = Conversation::default();
    conversation.push(ConversationMessage::user("record hello".to_string()));
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let drainer = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let mut driver = LoopDriver {
      model,
      conversation: UnsafeCell::new(conversation),
      stream_tx: tx,
    };

    agent_loop.run(&mut driver).await.unwrap();
    drainer.abort();

    assert_eq!(recorded.lock().unwrap().as_slice(), ["hello".to_string()]);
    // user → assistant(tool call) → tool result → assistant(final)
    assert_eq!(driver.conversation.into_inner().messages.len(), 4);
  }

  /// With `retain_tool_history`, only the most recent turns keep their
  /// tool calls & results in the prompt; earlier turns keep their text but
  /// lose all tool traffic. The [Conversation] itself is never modified.
  #[tokio::test]
  async fn retain_tool_history_strips_older_turns_only() {
    let tool_call_body = |id: &str, value: &str| {
      let args = serde_json::json!({ "value": value }).to_string();
      let chunk = serde_json::json!({
        "choices": [{
          "index": 0,
          "delta": {
            "role": "assistant",
            "content": null,
            "tool_calls": [{
              "index": 0,
              "id": id,
              "type": "function",
              "function": { "name": "probe--record", "arguments": args },
            }],
          },
          "finish_reason": null,
        }]
      })
      .to_string();
      let done = serde_json::json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
      })
      .to_string();
      format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
    };
    let final_body = concat!(
      "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
      "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
      "data: [DONE]\n\n",
    );

    let recorded_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let base_url = serve_sse_recording(
      vec![
        tool_call_body("t1", "one"),
        tool_call_body("t2", "two"),
        final_body.to_string(),
      ],
      Some(recorded_requests.clone()),
    )
    .await;

    let probe = Probe::default();
    let recorded = probe.recorded.clone();
    let model = OpenAiCompatibleConfig {
      base_url,
      api_key: String::new(),
      model: "test".to_string(),
    };
    let mut agent_loop = AgentLoop::default()
      .with_toolsets([Toolset::Immutable(Box::new(probe))].into_iter())
      .with_retain_tool_history(Some(1));

    // Seed the conversation with one completed turn of tool traffic. Turn
    // boundaries sit on user prompts, so turn 0 spans the first four
    // messages and the run below starts turn 1.
    let mut conversation = Conversation::default();
    conversation.push(ConversationMessage::user("earlier question".to_string()));
    conversation.push(ConversationMessage::assistant(
      "I used a tool".to_string(),
      vec![ToolCall {
        id: "t0".to_string(),
        name: "probe--record".to_string(),
        arguments: r#"{"value":"before"}"#.to_string(),
      }],
    ));
    conversation.push(ConversationMessage::tool(
      "t0".to_string(),
      "before-run result".to_string(),
    ));
    conversation.push(ConversationMessage::assistant(
      "all done earlier".to_string(),
      vec![],
    ));
    conversation.push(ConversationMessage::user("record things".to_string()));

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let drainer = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let mut driver = LoopDriver {
      model,
      conversation: UnsafeCell::new(conversation),
      stream_tx: tx,
    };

    agent_loop.run(&mut driver).await.unwrap();
    drainer.abort();
    let conversation = driver.conversation.into_inner();

    // All tool calls still execute despite the stripped history.
    assert_eq!(
      recorded.lock().unwrap().as_slice(),
      ["one".to_string(), "two".to_string()],
    );
    // The conversation keeps the full history, including the seeded turn.
    // user → asst(t0) → tool(t0) → asst → user → asst(t1) → tool(t1)
    //   → asst(t2) → tool(t2) → assistant(final)
    assert_eq!(conversation.messages.len(), 10);

    let requests = recorded_requests.lock().unwrap();
    assert_eq!(requests.len(), 3);

    // Turn 0: the seeded turn's tool traffic is gone, its text survives,
    // and the run's opening prompt is still there.
    let req0 = requests[0].clone();
    assert!(!req0.contains("t0"), "req0 leaked seeded tool call: {req0}");
    assert!(
      !req0.contains("before-run result"),
      "req0 leaked seeded tool result: {req0}",
    );
    assert!(req0.contains("earlier question"), "{req0}");
    assert!(req0.contains("I used a tool"), "{req0}");
    assert!(req0.contains("all done earlier"), "{req0}");
    assert!(req0.contains("record things"), "{req0}");

    // Turn 1: the run's first tool call & its result appear.
    let req1 = requests[1].clone();
    assert!(req1.contains("t1"), "{req1}");
    assert!(!req1.contains("t2"), "{req1}");

    // Turn 2: rounds within the run accumulate.
    let req2 = requests[2].clone();
    assert!(req2.contains("t1"), "{req2}");
    assert!(req2.contains("t2"), "{req2}");
  }

  /// A 401 response triggers one `OpenAiCompatible::refresh_auth` and the
  /// request is re-issued with the refreshed token.
  #[tokio::test]
  async fn prompt_retries_with_refreshed_token_on_401() {
    let sse_body = concat!(
      "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
      "data: [DONE]\n\n",
    );
    let responses = vec![
      "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
      format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body,
      ),
    ];
    let recorded: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let base_url = serve_responses_recording_auth(responses, Some(recorded.clone())).await;

    let model = RefreshableModel {
      base_url,
      model: "test".to_string(),
      refreshed: std::sync::atomic::AtomicBool::new(false),
    };

    let (message, _) = prompt(&model, &[], vec![], None, &empty_headers(), async |_| Ok(()))
      .await
      .unwrap();

    let ConversationMessage::Assistant { content, .. } = message else {
      panic!("expected an assistant message");
    };
    assert_eq!(content, "ok");

    // The initial request carries the stale token; the retry the fresh one.
    assert_eq!(
      recorded.lock().unwrap().as_slice(),
      [
        Some("Bearer stale".to_string()),
        Some("Bearer fresh".to_string()),
      ],
    );
  }
}

/// Wasm-only tests: drive the browser-fetch transport directly. Run with
/// `wasm-bindgen-test-runner` (Node or a browser).
#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
  use super::*;
  use crate::OpenAiCompatibleConfig;
  use wasm_bindgen_test::wasm_bindgen_test;

  /// The wasm cfg path issues the request through browser `fetch`; an
  /// unreachable endpoint must surface as a transport error, not panic.
  #[wasm_bindgen_test]
  async fn fetch_stream_errors_on_unreachable_endpoint() {
    let model = OpenAiCompatibleConfig {
      base_url: "http://127.0.0.1:1/v1".to_string(),
      api_key: String::new(),
      model: "test".to_string(),
    };
    let result = fetch_stream("http://127.0.0.1:1/v1/chat/completions", &model, "{}", &empty_headers()).await;
    assert!(result.is_err());
  }
}
