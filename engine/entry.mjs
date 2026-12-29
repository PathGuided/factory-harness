// The functions the Rust harness calls. Each takes and returns plain JSON values.
// `scripts/update-engine.sh` bundles this file with Modulator and the decision-request checker.
import { startModulator } from '@modulator/src/harness/modulator.mjs';
import { buildCompactionWorkbenchBlock, changedFiles, compact, compactAt, isTooLong, noteRequest, worktreeHunks } from '@modulator/src/harness/compaction.mjs';
import { REVIEW_PROMPT, splitReport } from '@modulator/src/harness/review.mjs';
import { parseSession } from '@modulator/src/harness/saved-session.mjs';
import { listFindings } from '@modulator/src/adapters/pi/isolated-review.mjs';
import { REMINDER_MESSAGE_TYPE } from '@modulator/src/adapters/pi/pi-hooks.mjs';
import { captureGitObservation } from '@modulator/src/adapters/pi/observations.mjs';
import { reviewFinishFields } from '@modulator/src/adapters/pi/spawn-review.mjs';
import {
  classifyProbe, formatReplayMessage, formatWitnessMessage, parseWitnessReply, searchPrompt,
} from '@modulator/src/adapters/pi/witness.mjs';
import { buildSecondLookPrompt, formatSecondLookMessage, parseSecondLookPicks } from '@modulator/src/harness/second-look.mjs';
import { checkRequest } from '@decision-requests/src/request.mjs';

let session = null;
let role = null;
let sessionId = null;
let savedWorkbenchDir = null;
// The finish attempt that waits for a review, and how to answer it.
let finishing = null;
let askForReview = null;
let answerReview = null;
let lastReview = null;
let deliveries = [];
let warnings = [];
let reminder = null;

const signal = () => new AbortController().signal;

/** `saved` is `{ startCommit, task, messages }` from an earlier process. */
export async function start({ saved, tools, disabledRules: optionDisabledRules = [], ...options }) {
  ({ role, sessionId } = options);
  savedWorkbenchDir = options.workbenchDir ?? null;
  const envDisabledRules = (process.env.MODULATOR_DISABLE_RULES ?? '')
    .split(',')
    .map(id => id.trim())
    .filter(Boolean);
  const disabledRules = [...new Set([...envDisabledRules, ...optionDisabledRules])];
  session = await startModulator({
    mode: 'active', fileTools: true,
    // The harness runs the review, and answers with `reviewed`.
    reviewRunner: ({ reviewBrief }) => new Promise(resolve => {
      answerReview = resolve;
      askForReview({ review: { brief: reviewBrief ?? '' } });
    }),
    // It also makes the copy. This describes the work, so a change during the review is noticed.
    createReviewWorkspace: ({ cwd }) => {
      const { git } = captureGitObservation(cwd);
      if (!git) throw new Error('Git cannot show the changes');
      return {
        kind: 'git_worktree', omittedLinks: [], gitDirty: git.dirty,
        headSha: git.head_sha ?? null, diffSha256: git.diff_sha256 ?? null, cleanup() {},
      };
    },
    stateDir: process.env.MODULATOR_STATE_DIR,
    ...options,
    disabledRules,
    saved: saved ? parseSession({ version: 1, ...saved }, tools) : null,
    onDelivery: (event, actions, outcomes) => deliveries.push({ event: event.type, actions, outcomes }),
    onWarning: warning => warnings.push(String(warning)),
    onUserSteer: (text, { call_ids: calls }) => { reminder = { text, calls }; },
  });
  return {
    startText: session.startText, unrestoredChecks: session.unrestoredChecks, limits: session.parentLimits,
    noteRequest: noteRequest(role), reviewPrompt: REVIEW_PROMPT,
  };
}

export async function turnStart() { await session.controller.onTurnStart(); }
/** Returns Modulator's reminders about the tool calls of this turn as `{ text, calls }`, or null. */
export async function turnEnd() {
  reminder = null;
  session.controller.onTurnEnd();
  return reminder;
}
export async function messageEnd(message) { session.controller.onMessageEnd({ message }); }

/** Modulator can change `input` in place, so return it. */
export async function toolCall(event) {
  const blocked = await session.controller.onToolCall(event);
  return { blocked: blocked?.block ? blocked.reason : null, input: event.input };
}

export async function toolResult(event) {
  return { content: (await session.controller.onToolResult(event))?.content ?? event.content };
}

/**
 * The builder wants to finish. Returns `{ review }` when Modulator wants a review first.
 * Then the harness runs one and calls `reviewed`. Both end with the result of `settle`.
 */
export async function finish({ report, requirements }) {
  const { brief, rejections } = splitReport(report);
  const review = new Promise(resolve => { askForReview = resolve; });
  finishing = session.controller.onFinishAttempt({
    finish_kind: 'stop', signal: signal(), review_brief: brief, rejected_findings: rejections, requirements,
  }).then(attempt => settle(attempt, requirements));
  return Promise.race([review, finishing]);
}

export async function reviewed(result) {
  answerReview(result);
  return finishing;
}

/** Decide as Modulator's own harness does. An unattended run must not report open problems as success. */
function settle(attempt, requirements) {
  const { reviewResult: review } = attempt;
  const decided = ['pass', 'needs-fix'].includes(review?.verdict);
  if (decided) {
    lastReview = { verdict: review.verdict, findings: review.verdict === 'pass' ? review.findings : listFindings(review), requirements };
  }
  if (!attempt.refused && attempt.rejectedFindings?.length && !attempt.changedSinceReview) {
    lastReview = { ...lastReview, verdict: 'rejected', rejected: attempt.rejectedFindings };
  }
  const result = { reviewed: false, findings: lastReview?.findings ?? [], rejectedFindings: lastReview?.rejected ?? [] };
  if (attempt.refused) {
    if (attempt.reviewBlocked || (review && !decided)) {
      return { ...result, blocked: `The review did not complete: ${review?.error ?? attempt.reason}` };
    }
    if (attempt.stopped) return { ...result, blocked: attempt.reason };
    return { ...result, refused: attempt.reason, checks: Boolean(attempt.ruleIds?.length) };
  }
  const skipped = attempt.reviewSkipReason ? ` Review skipped: ${attempt.reviewSkipReason}.` : '';
  const gates = session.openGates();
  if (gates.length) return { ...result, blocked: `Finish checks still open: ${gates.join(', ')}.${skipped}` };
  if (lastReview?.verdict === 'needs-fix') {
    return { ...result, blocked: `The last review asked for fixes and no later review passed.${skipped}` };
  }
  const covered = decided || Boolean(attempt.alreadyReviewed);
  if (session.reviewRequired && !covered) {
    return { ...result, blocked: `The current changes did not get the required review.${skipped}` };
  }
  // A review from before an instruction did not check that instruction.
  return { ...result, reviewed: covered && lastReview?.verdict === 'pass' && lastReview.requirements === requirements };
}

/** The reviewer wants to finish. Returns its verdict, or `{ refused }` with what to correct. */
export async function verdict(message) {
  const review = reviewFinishFields(message, sessionId);
  if (!review) return { refused: 'Reply with only the JSON verdict described in your instructions.' };
  const attempt = await session.controller.onFinishAttempt({ finish_kind: 'review_verdict', signal: signal(), ...review });
  if (attempt.refused) return { refused: attempt.reason };
  return { verdict: review.verdict, summary: review.review_result.summary, findings: review.review_result.findings };
}

/** What the witness is asked to do. It saves its probes in `witnessDir`. */
export async function witnessTask(input) { return searchPrompt(input); }

/** The probes that a witness names in its reply, or null if it is not such a reply. */
export async function witnesses(text) {
  return parseWitnessReply({ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text }] });
}

/** What one run of a probe says: `passed`, `probe-invalid`, `failed` or `timeout`. */
export async function judgeProbe(run) { return classifyProbe(run); }

/** Tell the builder which probes fail. `total` is how many ran again after a repair. */
export async function witnessMessage({ total, ...found }) {
  return total ? formatReplayMessage(found, total) : formatWitnessMessage(found);
}

/** What to ask for a second look: `{ mode, prompt }`, or null for no change or one that is too large. */
export async function secondLookRequest({ task, diff }) { return buildSecondLookPrompt({ task, diff }); }

/** Up to three parts of the task to check again, from the reply to that prompt, or null. */
export async function secondLookPicks({ text, mode }) {
  return parseSecondLookPicks({ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text }] }, mode);
}

/** Tell the builder which parts to check. */
export async function secondLookMessage({ model, mode, picks }) { return formatSecondLookMessage({ model, mode, picks }); }

/** The context size at which to shorten the conversation, or null without a known window. */
export async function shortenAt({ window, tokens }) {
  const at = compactAt(window, tokens);
  return Number.isFinite(at) ? Math.floor(at) : null;
}

export async function tooLong(reason) { return isTooLong(reason); }

/** Replace older steps with a record of them. Returns null when nothing can go. */
export async function shorten({ messages, window, note, cwd, startCommit, workbenchDir = null }) {
  // Modulator calls the decision tool "ask". Only use that name while it
  // records old steps. Recent calls must keep the name sent to the model.
  const decisions = messages.flatMap(message => message.role === 'assistant'
    ? message.content.filter(block => block.type === 'toolCall' && block.name === 'request_decision') : []);
  for (const call of decisions) call.name = 'ask';
  const reminders = new WeakMap(messages.filter(message => message.reminderCalls)
    .map(message => [message, { call_ids: message.reminderCalls }]));
  const wbDir = workbenchDir ?? savedWorkbenchDir;
  const workbench = role === 'build' && wbDir ? buildCompactionWorkbenchBlock(wbDir) : '';
  const result = compact(messages, {
    window, role, note, reminders,
    changed: changedFiles(cwd, startCommit),
    hunks: worktreeHunks(cwd, startCommit),
    workbench,
  });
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
  const entries = list => () => list.map(message => reminders.has(message)
    ? { type: 'custom_message', customType: REMINDER_MESSAGE_TYPE, details: reminders.get(message), message }
    : { type: 'message', message });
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
