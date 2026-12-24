// Compile-time constants: validation patterns, upstream URLs, and TTLs.

export const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
// The five intent labels, identical on both sides (Rust Intent::as_str and the
// routelet head.json labels). Anything else is rejected.
export const INTENT_LABELS = ["find_action", "integration", "chat", "memory", "agent"];
// Cap stored text so a misbehaving client can't write huge objects.
export const SAMPLE_MAX_TEXT_CHARS = 2000;
export const CODE_RE = /^[A-Z0-9][A-Z0-9-]{6,62}[A-Z0-9]$/;

export const ANTHROPIC_URL = "https://api.anthropic.com/v1/messages";
export const DEEPGRAM_TOKEN_URL = "https://api.deepgram.com/v1/auth/grant";
export const CARTESIA_TOKEN_URL = "https://api.cartesia.ai/access-token";
export const CARTESIA_API_VERSION = "2026-03-01";

// Daily usage entries are keyed by UTC date and only need to outlive the day
// they track, plus slack for clock skew at the boundary. After that the entry
// expires on its own, which is the daily reset.
export const DAILY_USAGE_TTL_SECONDS = 2 * 24 * 60 * 60;

// Default per-day budget for trial devices (no invite code). Mirrors the
// invite-record fields so trial and demo run on one metering model. Sized for
// ~20 voice turns/day against the flat per-turn estimates below.
export const TRIAL_DAILY_BUDGET = {
    input_tokens: 120_000,
    output_tokens: 12_000,
    deepgram: 20,
    cartesia: 20,
};

// Per-day budget for signed-in accounts (valid session JWT, no invite code).
// The upgrade tier the trial wall points users toward. Sized for ~50 turns/day.
export const ACCOUNT_DAILY_BUDGET = {
    input_tokens: 300_000,
    output_tokens: 30_000,
    deepgram: 50,
    cartesia: 50,
};

// Per-turn token estimates charged against the Anthropic budget. We charge a
// flat estimate sized for Haiku, up front, whatever the reply turns out to use.
// Pricier models are topped up afterwards, see MODEL_COST. Sized so the sample
// demo budget (600k in / 60k out) is roughly 100 turns/day.
export const EST_INPUT_TOKENS_PER_TURN = 6_000;
export const EST_OUTPUT_TOKENS_PER_TURN = 600;

// What a token costs relative to Haiku 4.5 ($1 in / $5 out per million), by
// model id prefix. Input and output scale alike on every current model. Models
// above 1 are charged for real usage on top of the flat estimate; see
// model_cost.ts. Prices: https://platform.claude.com/docs/en/about-claude/pricing
export const MODEL_COST: [prefix: string, cost: number][] = [
    ["claude-haiku-", 1],
    ["claude-sonnet-5", 2],
];
// The app uses no other model, so a request for one didn't come from it. Charged
// like the priciest current model.
export const MODEL_COST_UNLISTED = 10;

// How long upstream tokens live. The client caches and reuses a token for its
// lifetime (minting at startup, refreshing before expiry), so one token covers
// a session instead of one per turn/sentence. 3600s is each provider's max.
// These are narrowly scoped (STT-only / TTS-only) client tokens, so an hour is
// an acceptable blast radius if one leaks.
export const DEEPGRAM_TOKEN_TTL_SECONDS = 3600;
export const CARTESIA_TOKEN_TTL_SECONDS = 3600;

// Where Stripe sends the browser back after Checkout or the customer portal.
export const SITE_URL = "https://getpeeky.ai";
export const STRIPE_API_URL = "https://api.stripe.com/v1";
// Free trial on the in-app Checkout. Matches the public payment link on the
// landing page so both paths sell the same plan.
export const STRIPE_TRIAL_DAYS = 7;
// Webhook events with a timestamp further than this from now are treated as
// replays. Stripe's own recommended default.
export const STRIPE_SIGNATURE_TOLERANCE_SECONDS = 300;

// Per-day budget for paid (pro) accounts. Sized for ~250 turns/day, which is
// effectively "don't think about it" for one person.
export const PRO_DAILY_BUDGET = {
    input_tokens: 1_500_000,
    output_tokens: 150_000,
    deepgram: 250,
    cartesia: 250,
};
