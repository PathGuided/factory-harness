// The functions the Rust harness calls. Each takes and returns plain JSON values.
// `scripts/update-engine.sh` bundles this file with Modulator and the decision-request checker.
import { startModulator } from '@modulator/src/harness/modulator.mjs';
import { parseSession } from '@modulator/src/harness/saved-session.mjs';
import { checkRequest } from '@decision-requests/src/request.mjs';

let session = null;
let deliveries = [];
let warnings = [];

const signal = () => new AbortController().signal;

/** `saved` is `{ startCommit, task, messages }` from an earlier process. */
export async function start({ saved, tools, ...options }) {
  session = await startModulator({
    role: 'build', mode: 'active', reviewDepth: 0, fileTools: true,
    // The harness has no isolated review yet, and its result says `reviewed: false`.
    // Rules that ask for one stay loaded, but with `selfReview` off none is started.
    selfReview: false,
    reviewRunner: () => { throw new Error('This harness has no isolated review yet'); },
    stateDir: process.env.MODULATOR_STATE_DIR,
    ...options,
    saved: saved ? parseSession({ version: 1, ...saved }, tools) : null,
    onDelivery: (event, actions, outcomes) => deliveries.push({ event: event.type, actions, outcomes }),
    onWarning: warning => warnings.push(String(warning)),
  });
  return { startText: session.startText, unrestoredChecks: session.unrestoredChecks, limits: session.parentLimits };
}

export async function turnStart() { await session.controller.onTurnStart(); }
export async function turnEnd() { session.controller.onTurnEnd(); }
export async function messageEnd(message) { session.controller.onMessageEnd({ message }); }

/** Modulator can change `input` in place, so return it. */
export async function toolCall(event) {
  const blocked = await session.controller.onToolCall(event);
  return { blocked: blocked?.block ? blocked.reason : null, input: event.input };
}

export async function toolResult(event) {
  return { content: (await session.controller.onToolResult(event))?.content ?? event.content };
}

export async function finish({ brief, requirements }) {
  const attempt = await session.controller.onFinishAttempt({
    finish_kind: 'stop', signal: signal(), review_brief: brief, rejected_findings: [], requirements,
  });
  return {
    refused: Boolean(attempt.refused), stopped: Boolean(attempt.stopped), reason: attempt.reason ?? null,
    openGates: attempt.refused ? [] : session.openGates(),
  };
}

export async function cancel({ kind, reason }) {
  await session.controller.onCancelOrTimeout({ kind, reason });
}

export async function checkDecision(request) { return checkRequest(request); }

/** What Modulator did since the last call. */
export function drain() {
  const seen = { deliveries, warnings };
  deliveries = [];
  warnings = [];
  return seen;
}
