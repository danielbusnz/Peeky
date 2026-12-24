// Run with `npm test` (node --test, native TS stripping). Free and offline: KV
// and Anthropic are fakes.
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

// The Worker's sources import each other without file extensions, which the
// bundler resolves. Plain node needs the ".ts" spelled out.
registerHooks({
    resolve(specifier, context, nextResolve) {
        if (/^\.\.?\//.test(specifier) && !/\.[cm]?[jt]s$/.test(specifier)) {
            return nextResolve(`${specifier}.ts`, context);
        }
        return nextResolve(specifier, context);
    },
});
const { handleAnthropic } = await import("./anthropic.ts");

const FLAT = { input_tokens: 6000, output_tokens: 600 };

/** An SSE reply. The numbers are from a real "draw a cat". */
function sse(model: string, outputTokens: number): string {
    const usage = { input_tokens: 1445, cache_creation_input_tokens: 1221, output_tokens: 3 };
    const events: object[] = [
        { type: "message_start", message: { model, usage } },
        { type: "content_block_delta", delta: { type: "text_delta", text: 'caf\u00e9 "usage"' } },
        { type: "message_delta", usage: { output_tokens: outputTokens } },
    ];
    return events.map((e) => `event: x\ndata: ${JSON.stringify(e)}\n\n`).join("");
}

/** `text` in 7-byte chunks, so lines and characters get split. */
function chunked(text: string, onCancel = () => {}): ReadableStream<Uint8Array> {
    const bytes = new TextEncoder().encode(text);
    let at = 0;
    return new ReadableStream({
        pull(controller) {
            if (at >= bytes.length) return controller.close();
            controller.enqueue(bytes.slice(at, (at += 7)));
        },
        cancel: onCancel,
    });
}

/** Send one request through the handler. `read` consumes the reply. */
async function run(
    reply: ReadableStream<Uint8Array>,
    { status = 200, read = (r: Response): Promise<unknown> => r.text() } = {},
) {
    globalThis.fetch = async () => new Response(reply, { status });
    const store = new Map<string, string>();
    const pending: Promise<unknown>[] = [];
    const env = {
        USAGE_KV: {
            get: async (key: string) => store.get(key) ?? null,
            put: async (key: string, value: string) => void store.set(key, value),
        },
    };
    const request = new Request("https://proxy.test/v1/anthropic/messages", {
        method: "POST",
        headers: { "x-peeky-device-id": "11111111-2222-4333-8444-555555555555" },
        body: "{}",
    });
    const ctx = { waitUntil: (p: Promise<unknown>) => void pending.push(p) };
    const response = await handleAnthropic(request, env as never, ctx as never);
    const body = await read(response);
    await Promise.all(pending);
    const [usage] = [...store.values()].map((v) => JSON.parse(v));
    return {
        body,
        status: response.status,
        charged: { input_tokens: usage.input_tokens, output_tokens: usage.output_tokens },
    };
}

test("a Haiku turn costs the flat estimate, however long the reply", async () => {
    const { charged } = await run(chunked(sse("claude-haiku-4-5-20251001", 5000)));
    assert.deepEqual(charged, FLAT);
});

test("a picture costs twice its real output, and the reply is untouched", async () => {
    const reply = sse("claude-sonnet-5-6", 1399);
    const { charged, body } = await run(chunked(reply));
    assert.equal(body, reply);
    // Input: (1445 + 1.25 * 1221) * 2 = 5943, which the estimate covers.
    assert.deepEqual(charged, { input_tokens: 6000, output_tokens: 2798 });
});

test("a single mark stays within the flat estimate", async () => {
    const { charged } = await run(chunked(sse("claude-sonnet-5-6", 106)));
    assert.deepEqual(charged, FLAT);
});

test("a model the app never uses is charged at the top rate", async () => {
    const { charged } = await run(chunked(sse("claude-opus-5-6", 1000)));
    assert.deepEqual(charged, { input_tokens: 29713, output_tokens: 10000 });
});

test("a non-streaming reply is charged too", async () => {
    const message = {
        type: "message",
        model: "claude-sonnet-5-6",
        usage: { input_tokens: 10, output_tokens: 1000 },
    };
    const { charged } = await run(chunked(JSON.stringify(message)));
    assert.deepEqual(charged, { input_tokens: 6000, output_tokens: 2000 });
});

test("hanging up mid-picture stops Claude and keeps the flat estimate", async () => {
    let stopped = false;
    const reply = chunked(sse("claude-sonnet-5-6", 1399), () => {
        stopped = true;
    });
    const { charged } = await run(reply, {
        read: async (response) => {
            const reader = response.body!.getReader();
            for (let i = 0; i < 5; i++) await reader.read();
            await reader.cancel();
        },
    });
    assert.equal(stopped, true);
    assert.deepEqual(charged, FLAT);
});

test("an error reply passes through at the flat estimate", async () => {
    const error = '{"type":"error","error":{"type":"overloaded_error"}}';
    const { charged, body, status } = await run(chunked(error), { status: 529 });
    assert.equal(status, 529);
    assert.equal(body, error);
    assert.deepEqual(charged, FLAT);
});
