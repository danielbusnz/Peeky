//! One tool-only Claude call, surfacing each tool call as soon as its input
//! finishes streaming. Shared by the paths that act on the screen from a single
//! request (`find_action`, `draw`).

use super::Claude;
use futures_util::StreamExt;

impl Claude {
    /// POST `body` and call `on_tool(name, input)` for every `tool_use` block, in
    /// order, the moment it closes. `label` prefixes log lines and errors.
    pub(super) async fn stream_tool_calls(
        &self,
        label: &str,
        body: &serde_json::Value,
        mut on_tool: impl FnMut(&str, &serde_json::Value),
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let t_send = std::time::Instant::now();
        let response = self
            .apply_auth(self.http.post(&self.endpoint))
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "computer-use-2025-01-24")
            .header("content-type", "application/json")
            .json(body)
            .send()
            .await?;
        eprintln!(
            "[{label}] upload + response headers → {:?}",
            t_send.elapsed()
        );

        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            crate::upgrade::on_proxy_error(status.as_u16(), &body_text);
            return Err(format!("{label} API error {status}: {body_text}").into());
        }

        let mut stream = response.bytes_stream();
        // Bytes, because a chunk can end in the middle of a UTF-8 character.
        let mut buffer: Vec<u8> = Vec::new();
        let mut current_tool: Option<String> = None;
        let mut input_json = String::new();
        let mut first_byte_logged = false;
        let t_stream_start = std::time::Instant::now();

        while let Some(chunk) = stream.next().await {
            if !first_byte_logged {
                eprintln!("[{label}] first SSE byte → {:?}", t_stream_start.elapsed());
                first_byte_logged = true;
            }
            buffer.extend_from_slice(&chunk?);

            while let Some(idx) = buffer.windows(2).position(|w| w == b"\n\n") {
                let frame: Vec<u8> = buffer.drain(..idx + 2).collect();
                for line in std::str::from_utf8(&frame)?.lines() {
                    let Some(data) = line.strip_prefix("data: ") else {
                        continue;
                    };
                    let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                        continue;
                    };
                    match event["type"].as_str() {
                        Some("content_block_start") => {
                            current_tool = (event["content_block"]["type"] == "tool_use")
                                .then(|| event["content_block"]["name"].as_str())
                                .flatten()
                                .map(str::to_string);
                            input_json.clear();
                        }
                        Some("content_block_delta") => {
                            if event["delta"]["type"] == "input_json_delta"
                                && let Some(json) = event["delta"]["partial_json"].as_str()
                            {
                                input_json.push_str(json);
                            }
                        }
                        Some("content_block_stop") => {
                            let Some(name) = current_tool.take() else {
                                continue;
                            };
                            let json = if input_json.is_empty() {
                                "{}"
                            } else {
                                &input_json
                            };
                            if let Ok(input) = serde_json::from_str(json) {
                                on_tool(&name, &input);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        eprintln!("[{label}] stream complete → {:?}", t_stream_start.elapsed());
        Ok(())
    }
}
