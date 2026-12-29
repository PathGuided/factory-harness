// Programs run as the shell user, without credentials. See src/process.rs.
function normalize(args, options) {
  if (args && !Array.isArray(args)) return [[], args];
  return [args ?? [], options ?? {}];
}

function captureOptions(options, defaultLimit) {
  const ignoreOut = options.stdio === 'ignore' || (Array.isArray(options.stdio) && options.stdio[1] === 'ignore');
  const ignoreErr = options.stdio === 'ignore' || (Array.isArray(options.stdio) && options.stdio[2] === 'ignore');
  const limit = options.maxBuffer ?? defaultLimit;
  const maxBuffer = Number.isFinite(limit) && limit > 0 ? Math.min(Math.ceil(limit), 0xffffffff) : 0;
  return [maxBuffer, ignoreOut, ignoreErr];
}

function runHost(file, args, options, capture) {
  // The program gets the shell user's environment, so pass on only what the caller changed.
  const env = Object.fromEntries(Object.entries(options.env ?? {}).filter(([name, value]) => process.env[name] !== value));
  const input = options.input == null ? null
    : typeof options.input === 'string' ? options.input : Buffer.from(options.input).toString('utf8');
  const timeout = Number.isFinite(options.timeout) && options.timeout > 0
    ? Math.min(Math.ceil(options.timeout), 0xffffffff)
    : 0;
  return __host.exec(file, args, options.cwd ?? __host.cwd(), env, input, timeout, capture);
}

export function execFileSync(file, rawArgs = [], rawOptions = {}) {
  const [args, options] = normalize(rawArgs, rawOptions);
  const [error, status, stdout, stderr] = runHost(file, args, options, captureOptions(options, 0));
  const asText = Boolean(options.encoding && options.encoding !== 'buffer');
  if (error || status !== 0) {
    throw Object.assign(new Error(`Command failed: ${file} ${args.join(' ')}\n${stderr}`), {
      status: error ? null : status,
      stdout: asText ? stdout : Buffer.from(stdout),
      stderr: asText ? stderr : Buffer.from(stderr),
      ...(error ? { code: error } : {}),
    });
  }
  return asText ? stdout : Buffer.from(stdout);
}

export function spawnSync(file, rawArgs = [], rawOptions = {}) {
  const [args, options] = normalize(rawArgs, rawOptions);
  const capture = captureOptions(options, 1024 * 1024);
  const [, ignoreOut, ignoreErr] = capture;
  const [error, status, stdout, stderr] = runHost(file, args, options, capture);
  const asText = Boolean(options.encoding && options.encoding !== 'buffer');
  const encode = text => asText ? text : Buffer.from(text);
  const out = ignoreOut ? null : encode(stdout);
  const errOut = ignoreErr ? null : encode(stderr);
  if (error) {
    const err = Object.assign(new Error(`spawnSync ${file} ${error}`), {
      code: error, syscall: `spawnSync ${file}`, path: file, spawnargs: args,
    });
    const timedOut = error === 'ETIMEDOUT';
    return {
      pid: 0,
      output: timedOut ? [null, out, errOut] : null,
      stdout: timedOut ? out : null,
      stderr: timedOut ? errOut : null,
      status: null,
      signal: timedOut ? 'SIGTERM' : null,
      error: err,
    };
  }
  return { pid: 0, output: [null, out, errOut], stdout: out, stderr: errOut, status, signal: null };
}

const unsupported = () => { throw new Error('The embedded engine starts no background processes'); };
export const execFile = unsupported;
export const spawn = unsupported;
