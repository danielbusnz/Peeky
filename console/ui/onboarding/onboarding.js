// Onboarding screen. A blank invite code starts the free trial tier; an
// entered code or the user's own provider keys are verified before they take
// effect. Shows the push-to-talk hotkey, then spawns the peeky agent and closes.

// TODO: Pop sound disabled - not working on macOS (see GitHub issue)
// const popSound = new Audio("pop.mp3");
// popSound.preload = "auto";

// Invite code: press Enter to check it against the proxy before committing.
// Green outline + check = usable; red outline + x = rejected. Informational
// only; the code is still saved when the cursor button is clicked.
const codeInput = document.getElementById("invite-code");
const codeStatus = document.getElementById("invite-status");
const gateHint = document.getElementById("gate-hint");

function setHint(msg) {
    gateHint.textContent = msg || "";
}

// One-shot wobble to flag a field; the reflow lets it retrigger each click.
function shake(el) {
    el.classList.remove("shake");
    void el.offsetWidth;
    el.classList.add("shake");
    el.addEventListener("animationend", () => el.classList.remove("shake"), { once: true });
}

function setInviteState(state) {
    codeInput.classList.remove("valid", "invalid");
    codeStatus.classList.remove("valid", "invalid", "checking");
    if (state === "valid" || state === "invalid") {
        codeInput.classList.add(state);
        codeStatus.classList.add(state);
    } else if (state === "checking") {
        codeStatus.classList.add("checking");
    }
}

// The continue button doubles as the no-friction trial entry: with nothing
// typed it reads "Get started", and flips to "Continue" the moment a code
// is entered (or in the key-entry mode).
const continueBtn = document.getElementById("enroll-continue");

function updateContinueLabel() {
    const win = document.querySelector(".window");
    const inKeys = win.classList.contains("show-byok");
    continueBtn.textContent = inKeys || codeInput.value.trim() ? "Continue" : "Get started";
}

// The invite/key inputs hide behind this link; almost nobody needs them.
document.getElementById("access-toggle").addEventListener("click", () => {
    const win = document.querySelector(".window");
    win.classList.toggle("show-access");
    if (win.classList.contains("show-access")) codeInput.focus();
});

// Clear any prior result the moment the user edits, so stale feedback doesn't
// linger over a code that no longer matches it.
codeInput.addEventListener("input", () => {
    setInviteState(null);
    setHint("");
    updateContinueLabel();
});

codeInput.addEventListener("keydown", async (e) => {
    if (e.key !== "Enter") return;
    e.preventDefault();
    const code = codeInput.value.trim().toUpperCase();
    if (!code) {
        setInviteState(null);
        return;
    }
    codeInput.value = code; // reflect the normalized value we actually check
    setInviteState("checking");
    try {
        await window.__TAURI__.core.invoke("verify_invite_code", { code });
        setInviteState("valid");
    } catch (err) {
        setInviteState("invalid");
    }
});

// Bring-your-own-keys: swap the invite field for the provider key fields,
// and reflect which keys are already stored so a blank submit keeps them.
const byokFields = {
    anthropic: document.getElementById("key-anthropic"),
    deepgram: document.getElementById("key-deepgram"),
    cartesia: document.getElementById("key-cartesia"),
};
const byokLabels = { anthropic: "Anthropic", deepgram: "Deepgram", cartesia: "Cartesia" };

document.getElementById("byok-toggle").addEventListener("click", () => {
    document.querySelector(".window").classList.add("show-byok");
    byokFields.anthropic.focus();
    updateContinueLabel();
});
document.getElementById("byok-back").addEventListener("click", () => {
    document.querySelector(".window").classList.remove("show-byok");
    setHint("");
    updateContinueLabel();
});

// Editing a key field clears its pass/fail mark and any gate hint.
for (const field of Object.values(byokFields)) {
    field.addEventListener("input", () => {
        field.classList.remove("valid", "invalid");
        setHint("");
    });
}

// Mark already-saved providers so the user knows a blank field is kept.
(async () => {
    try {
        const status = await window.__TAURI__.core.invoke("api_keys_status");
        for (const [name, field] of Object.entries(byokFields)) {
            if (status[name]) {
                field.classList.add("saved");
                field.placeholder = `${byokLabels[name]} key saved · leave blank to keep`;
            }
        }
    } catch (_) {
        // No Tauri (e.g. opened in a plain browser); leave defaults.
    }
})();

function isMac() {
    return /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent || "");
}

// The access-step subtitle pre-teaches the hotkey; match it to the platform.
document.getElementById("enroll-hotkey").textContent = isMac() ? "⌃ Space" : "Ctrl+Space";

// Swap the welcome view for the "how to use it" card, filling in the
// platform's push-to-talk chord. macOS uses Ctrl+Space (the cross-platform
// winit hotkey); other platforms read the same.
function showHowTo() {
    document.getElementById("hotkey-combo").textContent = isMac() ? "⌃ Space" : "Ctrl + Space";
    document.querySelector(".window").classList.add("show-howto");
}

// macOS only: prompt for the agent's mic + accessibility permissions while the
// launcher is in the foreground. Screen Recording is deliberately NOT requested
// here: we spawn the agent (peeky) detached and exit, so peeky is its own TCC
// responsible process and a launcher-side grant would land on the wrong identity
// (com.peeky.settings) and add a second, useless "Peeky" entry to the Screen
// Recording list. peeky requests Screen Recording itself on first run. Mic is
// API-grantable; accessibility can't be auto-granted, so we open its pane and
// continue (the hotkey starts working once the user toggles it). Commands come
// from tauri-plugin-macos-permissions.
//
// Resolves once the mic prompt is answered, skipped, or timed out. The agent
// opens its mic stream at startup and a stream opened before the grant stays
// silent, so it must not spawn while the prompt is still up.
const MIC_POLL_MS = 500;
const MIC_WAIT_MS = 30000;
let waitingForMic = false;
let skipMicWait = false;

async function requestMacPermissions(invoke) {
    try {
        if (!(await invoke("plugin:macos-permissions|check_microphone_permission"))) {
            await invoke("plugin:macos-permissions|request_microphone_permission");
            await waitForMic(invoke);
        }
    } catch (err) {
        console.error("[welcome] microphone permission request failed:", err);
    }
    try {
        if (!(await invoke("plugin:macos-permissions|check_accessibility_permission"))) {
            await invoke("plugin:macos-permissions|request_accessibility_permission");
        }
    } catch (err) {
        console.error("[welcome] accessibility permission request failed:", err);
    }
}

// The plugin's request returns before the user answers and its check can't tell
// "denied" from "not asked yet", so poll for the grant and offer a way out.
async function waitForMic(invoke) {
    document.querySelector(".howto-title").textContent = "Allow the microphone";
    document.querySelector(".howto-sub").textContent = "Peeky can't hear you without it.";
    document.getElementById("howto-done").textContent = "Skip";
    waitingForMic = true;
    const deadline = Date.now() + MIC_WAIT_MS;
    while (!skipMicWait && Date.now() < deadline) {
        if (await invoke("plugin:macos-permissions|check_microphone_permission")) break;
        await new Promise((r) => setTimeout(r, MIC_POLL_MS));
    }
    waitingForMic = false;
}

// True when the key-entry panel is the active enrollment mode.
function inBYOK() {
    return document.querySelector(".window").classList.contains("show-byok");
}

// The gate. Resolves true for the trial path (blank invite code), or when the
// active path has working credentials: an entered invite code verified against
// the proxy, or all three provider keys live-checked. Paints the relevant
// fields so a bad code or typo'd key shows why it was blocked.
async function hasValidCredentials(invoke) {
    if (inBYOK()) {
        const keys = {
            anthropic: byokFields.anthropic.value.trim(),
            deepgram: byokFields.deepgram.value.trim(),
            cartesia: byokFields.cartesia.value.trim(),
        };
        // A blank field is only allowed if that provider already has a saved
        // key (the backend falls back to the keychain for blanks).
        let anyBlank = false;
        for (const [name, field] of Object.entries(byokFields)) {
            if (!keys[name] && !field.classList.contains("saved")) {
                shake(field);
                anyBlank = true;
            }
        }
        if (anyBlank) {
            setHint("Enter all three API keys, or use an invite code.");
            return false;
        }
        setHint("Checking your keys…");
        let status;
        try {
            status = await invoke("verify_api_keys", keys);
        } catch (_) {
            setHint("Couldn't reach the providers. Check your connection.");
            return false;
        }
        for (const [name, field] of Object.entries(byokFields)) {
            field.classList.remove("valid", "invalid");
            field.classList.add(status[name] ? "valid" : "invalid");
            if (!status[name]) shake(field);
        }
        const allValid = status.anthropic && status.deepgram && status.cartesia;
        setHint(allValid ? "" : "One or more keys didn't work.");
        return allValid;
    }

    const code = codeInput.value.trim().toUpperCase();
    if (!code) {
        // No code = trial tier. The proxy defaults a device with no invite
        // code to the per-day trial budget, so let the user start without one.
        return true;
    }
    codeInput.value = code;
    setInviteState("checking");
    try {
        await invoke("verify_invite_code", { code });
        setInviteState("valid");
        return true;
    } catch (_) {
        setInviteState("invalid");
        setHint("That access code isn't valid.");
        shake(codeInput);
        return false;
    }
}

// The cursor button just advances to the enrollment step; the credential
// gate runs when the user hits Continue there.
document.getElementById("cursor-button").addEventListener("click", () => {
    // TODO: Pop sound disabled - not working on macOS
    // popSound.currentTime = 0;
    // popSound.play().catch(() => { });

    document.querySelector(".window").classList.add("show-enroll");
});

document.getElementById("enroll-continue").addEventListener("click", async () => {
    const { invoke } = window.__TAURI__.core;

    // Gate: can't advance without a valid code or working keys.
    if (!(await hasValidCredentials(invoke))) return;

    // Save invite code if entered
    const code = codeInput.value.trim().toUpperCase();
    if (code) {
        try {
            await invoke("save_invite_code", { code });
        } catch (err) {
            console.error("[welcome] save invite code failed:", err);
        }
    }

    // Persist any entered provider keys (blank fields are kept as-is).
    const anthropic = byokFields.anthropic.value.trim();
    const deepgram = byokFields.deepgram.value.trim();
    const cartesia = byokFields.cartesia.value.trim();
    if (anthropic || deepgram || cartesia) {
        try {
            await invoke("save_api_keys", { anthropic, deepgram, cartesia });
        } catch (err) {
            console.error("[welcome] save api keys failed:", err);
        }
    }

    // Show the hotkey card. Onboarding is finalized + peeky spawned only when
    // the user acknowledges it, so they always see how to talk before it starts.
    showHowTo();
});

// Escape steps back: enrollment returns to the welcome screen; the welcome
// screen closes the launcher (next launch shows it again). Registered via a
// window-global slot so re-evaluating this script (the test harness does, per
// test) replaces the listener instead of stacking duplicates.
if (window.__peekyEscapeHandler) {
    document.removeEventListener("keydown", window.__peekyEscapeHandler);
}
window.__peekyEscapeHandler = (e) => {
    if (e.key !== "Escape") return;
    const win = document.querySelector(".window");
    if (win.classList.contains("show-enroll") && !win.classList.contains("show-howto")) {
        win.classList.remove("show-enroll", "show-access", "show-byok");
        setHint("");
        updateContinueLabel();
        return;
    }
    window.__TAURI__?.window.getCurrentWindow().close();
};
document.addEventListener("keydown", window.__peekyEscapeHandler);

let finishing = false;

document.getElementById("howto-done").addEventListener("click", async () => {
    // While the mic prompt is up this button reads "Skip".
    if (finishing) {
        skipMicWait = waitingForMic;
        return;
    }
    finishing = true;
    const { invoke } = window.__TAURI__.core;

    if (isMac()) await requestMacPermissions(invoke);

    // Mark onboarding complete so the next launch skips this screen. After the
    // prompts, so closing the window mid-prompt brings setup back next time.
    await invoke("mark_onboarded").catch(() => { });

    // Fire-and-forget: the agent runs as its own process, so don't block the
    // window close on it booting.
    invoke("spawn_peeky").catch((err) =>
        console.error("[welcome] spawn peeky failed:", err),
    );

    window.__TAURI__.window.getCurrentWindow().close();
});
