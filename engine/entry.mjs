// The functions the Rust harness calls. Each takes and returns plain JSON values.
// `scripts/update-engine.sh` bundles this file with Modulator and the decision-request checker.
import { startModulator } from '@modulator/src/harness/modulator.mjs';
import { changedFiles, compact, compactAt, isTooLong, noteRequest } from '@modulator/src/harness/compaction.mjs';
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
  return {
    startText: session.startText, unrestoredChecks: session.unrestoredChecks, limits: session.parentLimits,
    noteRequest: noteRequest('build'),
  };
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

/** The context size at which to shorten the conversation, or null without a known window. */
export async function shortenAt({ window, tokens }) {
  const at = compactAt(window, tokens);
  return Number.isFinite(at) ? Math.floor(at) : null;
}

export async function tooLong(reason) { return isTooLong(reason); }

/** Replace older steps with a record of them. Returns null when nothing can go. */
export async function shorten({ messages, window, note, cwd, startCommit }) {
  // Modulator calls the decision tool "ask". Only use that name while it
  // records old steps. Recent calls must keep the name sent to the model.
  const decisions = messages.flatMap(message => message.role === 'assistant'
    ? message.content.filter(block => block.type === 'toolCall' && block.name === 'request_decision') : []);
  for (const call of decisions) call.name = 'ask';
  const result = compact(messages, { window, note, changed: changedFiles(cwd, startCommit) });
  for (const call of decisions) call.name = 'request_decision';
  if (!result) return null;
  // The most recent results may have been cut to a per-tool allowance.
  // Operator answers must survive in full, even in a batch of long results.
  const answers = new Map(messages
    .filter(message => message.role === 'toolResult' && message.toolName === 'request_decision')
    .map(message => [message.toolCallId, message.content]));
  for (const message of result.inserted) {
    if (message.role === 'toolResult' && answers.has(message.toolCallId)) {
      message.content = answers.get(message.toolCallId);
    }
  }
  const entries = list => () => list.map(message => ({ type: 'message', message }));
  // Rules may repeat the reminders that are gone.
  session.controller.onSessionCompact({}, {
    sessionManager: { getEntries: entries(messages), buildContextEntries: entries(result.messages) },
  });
  const { inserted, kept, steps, leftOut, tokens } = result;
  return { inserted, kept, steps, leftOut, tokens };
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
