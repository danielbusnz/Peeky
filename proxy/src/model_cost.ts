// Charges requests to pricier models for what they really used. The daily
// budgets and the flat per-turn estimate assume Haiku; a drawing runs on Sonnet
// and can write several times the estimated output. The reply says which model
// answered and how many tokens it took, so we read it as it streams past. The
// request stays unread, because buffering it would delay the upload.

import {
    EST_INPUT_TOKENS_PER_TURN,
    EST_OUTPUT_TOKENS_PER_TURN,
    MODEL_COST,
    MODEL_COST_UNLISTED,
} from "./constants";

/** What a reply reported. */
export interface ReplyUsage {
    model: string;
    /** Weighted by the cache prices, so one unit is one uncached input token. */
    input_tokens: number;
    output_tokens: number;
}

/**
 * Budget to charge on top of the flat estimate, in Haiku-equivalent tokens.
 * Null when the estimate already covers it, which is always so for Haiku.
 */
export function extraCharge(
    usage: ReplyUsage,
): { input_tokens: number; output_tokens: number } | null {
    const cost =
        MODEL_COST.find(([prefix]) => usage.model.startsWith(prefix))?.[1] ?? MODEL_COST_UNLISTED;
    if (cost <= 1) return null;
    const extra = {
        input_tokens: Math.max(0, Math.ceil(usage.input_tokens * cost) - EST_INPUT_TOKENS_PER_TURN),
        output_tokens: Math.max(0, Math.ceil(usage.output_tokens * cost) - EST_OUTPUT_TOKENS_PER_TURN),
    };
    return extra.input_tokens || extra.output_tokens ? extra : null;
}

/**
 * Pass `body` through untouched, calling `onUsage` when it completes. A reply
 * the client hangs up on never gets there and keeps the flat estimate: the
 * runtime drops the request, so waiting for its end would only log a hang.
 */
export function watchUsage(
    body: ReadableStream<Uint8Array>,
    onUsage: (usage: ReplyUsage) => void,
): ReadableStream<Uint8Array> {
    const decoder = new TextDecoder();
    let partialLine = "";
    let seen: ReplyUsage | null = null;
    const reader = body.getReader();
    // On some barge-ins the Workers runtime logs "Network connection lost" for a
    // body that passes through our code. Harmless: Claude is still stopped and
    // the client is gone. pipeThrough and pipeTo log it more often than this.
    return new ReadableStream<Uint8Array>({
        async pull(controller) {
            try {
                const { done, value } = await reader.read();
                if (done) {
                    seen = readLine(partialLine, seen);
                    if (seen) onUsage(seen);
                    controller.close();
                    return;
                }
                controller.enqueue(value);
                const lines = (partialLine + decoder.decode(value, { stream: true })).split("\n");
                partialLine = lines.pop() ?? "";
                for (const line of lines) seen = readLine(line, seen);
            } catch (error) {
                controller.error(error);
            }
        },
        cancel: (reason) => reader.cancel(reason),
    });
}

/**
 * Update `seen` from one line of the reply. Handles both shapes: the SSE events
 * that carry usage, and the single JSON message of a non-streaming request.
 */
function readLine(line: string, seen: ReplyUsage | null): ReplyUsage | null {
    const json = line.startsWith("data: ") ? line.slice(6) : line;
    // Nearly every line is a text delta. Skip those without parsing them.
    if (!json.startsWith("{") || !json.includes('"usage"')) return seen;
    try {
        const event = JSON.parse(json);
        if (event.type === "message_start") return fromMessage(event.message);
        if (event.type === "message") return fromMessage(event);
        if (event.type === "message_delta" && seen) {
            return { ...seen, output_tokens: event.usage.output_tokens ?? seen.output_tokens };
        }
    } catch {
        // Not a line we understand. The flat estimate still stands.
    }
    return seen;
}

function fromMessage(message: {
    model: string;
    usage: {
        input_tokens?: number;
        cache_creation_input_tokens?: number;
        cache_read_input_tokens?: number;
        output_tokens?: number;
    };
}): ReplyUsage {
    const u = message.usage;
    return {
        model: message.model,
        input_tokens:
            (u.input_tokens ?? 0) +
            1.25 * (u.cache_creation_input_tokens ?? 0) +
            0.1 * (u.cache_read_input_tokens ?? 0),
        output_tokens: u.output_tokens ?? 0,
    };
}
