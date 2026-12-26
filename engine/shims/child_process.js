// Programs run as the shell user, without credentials. See src/process.rs.
export function execFileSync(file, args = [], options = {}) {
  // The program gets the shell user's environment, so pass on only what the caller changed.
  const env = Object.fromEntries(Object.entries(options.env ?? {}).filter(([name, value]) => process.env[name] !== value));
  const run = __host.exec(file, args, options.cwd ?? __host.cwd(), env, options.input ?? null, options.timeout ?? 0);
  const [error, status, stdout, stderr] = run;
  if (error || status !== 0) {
    throw Object.assign(new Error(`Command failed: ${file} ${args.join(' ')}\n${stderr}`), {
      status, stdout, stderr, ...(error ? { code: error } : {}),
    });
  }
  return options.encoding && options.encoding !== 'buffer' ? stdout : Buffer.from(stdout);
}

const unsupported = () => { throw new Error('The embedded engine starts no background processes'); };
export const execFile = unsupported;
export const spawn = unsupported;
export const spawnSync = unsupported;
