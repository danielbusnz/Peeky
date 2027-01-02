// Run with `npm test` (node --test, native TS stripping). Free and offline:
// KV, D1 and GitHub are fakes.
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { type TestContext, test } from "node:test";

// The Worker's sources import each other without file extensions, which the
// bundler resolves. Plain node needs the ".ts" spelled out, and the handler
// has to be imported after the hook is in place.
registerHooks({
    resolve(specifier, context, nextResolve) {
        if (/^\.\.?\//.test(specifier) && !/\.[cm]?[jt]s$/.test(specifier)) {
            return nextResolve(`${specifier}.ts`, context);
        }
        return nextResolve(specifier, context);
    },
});
const { handleGithubCallback } = await import("./github.ts");

const STATE = "11111111-2222-4333-8444-555555555555";
const KEY = `oauthstate:${STATE}`;

function fakeKv(entries: Record<string, string>) {
    const store = new Map(Object.entries(entries));
    return {
        store,
        get: async (key: string) => store.get(key) ?? null,
        put: async (key: string, value: string) => void store.set(key, value),
        delete: async (key: string) => void store.delete(key),
    };
}

/** A D1 stand-in with no users in it, or one whose every query fails. */
function fakeDb(failWith: string | null) {
    return {
        prepare() {
            const statement = {
                bind: () => statement,
                first: async () => {
                    if (failWith) throw new Error(failWith);
                    return null;
                },
                run: async () => {
                    if (failWith) throw new Error(failWith);
                    return { success: true };
                },
            };
            return statement;
        },
    };
}

// GitHub hands over a token, then a profile with no public email and no
// verified one, so the Stripe claim (which needs an email) is skipped.
globalThis.fetch = async (url) => {
    const target = String(url);
    if (target.endsWith("/login/oauth/access_token")) return Response.json({ access_token: "t" });
    if (target.endsWith("/user/emails")) return Response.json([]);
    if (target.endsWith("/user")) {
        return Response.json({ id: 42, login: "octo", name: null, email: null, avatar_url: null });
    }
    throw new Error(`unexpected fetch: ${target}`);
};

function env(overrides: Record<string, unknown> = {}) {
    return {
        USAGE_KV: fakeKv({ [KEY]: JSON.stringify({ status: "pending" }) }),
        DB: fakeDb(null),
        GITHUB_CLIENT_ID: "id",
        GITHUB_CLIENT_SECRET: "secret",
        JWT_SECRET: "test-signing-secret",
        ...overrides,
    };
}

function callback(bindings: ReturnType<typeof env>): Promise<Response> {
    const request = new Request(`https://proxy.test/auth/github/callback?code=abc&state=${STATE}`);
    return handleGithubCallback(request, bindings as never);
}

/** Keep the handler's expected error logging out of the test output. */
function capturedErrors(t: TestContext): string[] {
    const logged: string[] = [];
    t.mock.method(console, "error", (...args: unknown[]) => {
        logged.push(args.map(String).join(" "));
    });
    return logged;
}

test("a finished sign-in shows the signed-in page and parks a token", async () => {
    const bindings = env();
    const response = await callback(bindings);
    assert.equal(response.status, 200);
    assert.match(await response.text(), /Signed in to Peeky/);

    const parked = JSON.parse(bindings.USAGE_KV.store.get(KEY) ?? "{}");
    assert.equal(parked.status, "done");
    assert.equal(parked.token.split(".").length, 3);
});

test("a database error becomes a page, not Cloudflare's error 1101", async (t) => {
    const logged = capturedErrors(t);
    const bindings = env({ DB: fakeDb("D1_ERROR: no such column: stripe_customer_id") });
    const response = await callback(bindings);
    const page = await response.text();

    // Still an error for the Worker's metrics, and still explained in the log.
    assert.equal(response.status, 500);
    assert.match(page, /Sign-in failed/);
    assert.ok(logged.some((line) => line.includes("no such column")));
    // The cause is for the log only.
    assert.doesNotMatch(page, /D1_ERROR|stripe_customer_id/);
    // The app keeps polling a pending state instead of collecting half a session.
    assert.equal(JSON.parse(bindings.USAGE_KV.store.get(KEY) ?? "{}").status, "pending");
});

test("a missing signing secret becomes a page too", async (t) => {
    const logged = capturedErrors(t);
    const response = await callback(env({ JWT_SECRET: undefined }));
    assert.equal(response.status, 500);
    assert.match(await response.text(), /Sign-in failed/);
    assert.equal(logged.length, 1);
});

test("a state we never issued still gets the expired page", async () => {
    const response = await callback(env({ USAGE_KV: fakeKv({}) }));
    assert.equal(response.status, 200);
    assert.match(await response.text(), /Sign-in link expired/);
});
