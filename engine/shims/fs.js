// Synchronous file access through the host. An import that is missing here stops
// the engine from loading, so an engine update cannot silently lose one.
import { execFileSync } from 'node:child_process';
import { dirname } from 'node:path';

const host = globalThis.__host;

const pathOf = path => path instanceof URL ? path.pathname : String(path);

function check([code, value], path) {
  if (code) throw Object.assign(new Error(`${code}: ${pathOf(path)}`), { code, path: pathOf(path) });
  return value;
}

class Stats {
  constructor([kind, size, mtimeMs, ctimeMs, ino, dev, mode, nlink]) {
    Object.assign(this, { kind, size, mtimeMs, ctimeMs, ino, dev, mode, nlink });
  }
  isFile() { return this.kind === 'file'; }
  isDirectory() { return this.kind === 'dir'; }
  isSymbolicLink() { return this.kind === 'link'; }
}

const stat = follow => (path, options) => {
  const result = host.stat(pathOf(path), follow);
  if (options?.throwIfNoEntry === false && ['ENOENT', 'ENOTDIR'].includes(result[0])) return undefined;
  return new Stats(check(result, path));
};
export const statSync = stat(true);
export const lstatSync = stat(false);
export const existsSync = path => !host.stat(pathOf(path), true)[0];

export const constants = { F_OK: 0, X_OK: 1, W_OK: 2, R_OK: 4 };
export const accessSync = (path, mode = 0) => { check(host.access(pathOf(path), mode), path); };

export function readFileSync(path, options) {
  const encoding = typeof options === 'string' ? options : options?.encoding;
  if (host.compaction) {
    if (host.compaction.remaining-- <= 0) throw new Error('Compaction preview limit reached');
    const text = check(host.preview(pathOf(path), host.compaction.workbench), path);
    return encoding ? text : Buffer.from(text);
  }
  if (encoding) return check(host.readText(pathOf(path)), path);
  return Buffer.from(check(host.readBytes(pathOf(path)), path));
}

export function readdirSync(path, options) {
  const names = check(host.readdir(pathOf(path)), path);
  return options?.withFileTypes
    ? names.map(name => Object.assign(lstatSync(`${pathOf(path)}/${name}`), { name, parentPath: pathOf(path) }))
    : names;
}

export function opendirSync(path) {
  const dir = pathOf(path);
  const names = check(host.readdir(dir), path);
  let index = 0;
  return {
    path: dir,
    readSync() {
      if (index >= names.length) return null;
      const name = names[index++];
      return Object.assign(lstatSync(`${dir}/${name}`), { name, parentPath: dir });
    },
    closeSync() {},
  };
}

export const realpathSync = path => check(host.realpath(pathOf(path)), path);
realpathSync.native = realpathSync;
export const readlinkSync = path => check(host.readlink(pathOf(path)), path);

export const mkdirSync = (path, options = {}) => {
  if (temporary.has(dirname(pathOf(path)))) {
    execFileSync('mkdir', ['-m', '700', '--', pathOf(path)]);
    return;
  }
  check(host.mkdir(pathOf(path), options.recursive === true, options.mode ?? 0o777), path);
};
export const writeFileSync = (path, data, options = {}) => {
  const opts = typeof options === 'string' ? { encoding: options } : (options ?? {});
  check(host.write(pathOf(path), String(data), opts.flag ?? 'w', opts.mode ?? 0o666), path);
};
export const appendFileSync = (path, data, options = {}) => {
  const opts = typeof options === 'string' ? { encoding: options } : (options ?? {});
  check(host.write(pathOf(path), String(data), opts.flag ?? 'a', opts.mode ?? 0o666), path);
};
export const renameSync = (from, to) => { check(host.rename(pathOf(from), pathOf(to)), from); };
export const unlinkSync = path => { check(host.remove(pathOf(path), false), path); };
export const rmdirSync = path => { check(host.remove(pathOf(path), true), path); };

const files = new Map();
let lastFile = 100;
export function openSync(path, flags = 'r') {
  if (flags !== 'r') throw new Error(`Unsupported open mode: ${flags}`);
  files.set(++lastFile, { data: readFileSync(path), offset: 0 });
  return lastFile;
}
export function readSync(file, buffer, offset = 0, length = buffer.length - offset, position = null) {
  const open = files.get(file);
  const from = position ?? open.offset;
  const chunk = open.data.subarray(from, from + length);
  buffer.set(chunk, offset);
  if (position === null) open.offset += chunk.length;
  return chunk.length;
}
export const closeSync = file => { files.delete(file); };

// Only the temporary Git index uses these operations. Run them as Git's user,
// so the harness never writes as root through paths the shell user controls.
const temporary = new Set();
export const mkdtempSync = prefix => {
  const path = `${prefix}${host.uuid()}`;
  execFileSync('mkdir', ['-m', '700', '--', path]);
  temporary.add(path);
  return path;
};
export const copyFileSync = (from, to) => { execFileSync('cp', ['--', pathOf(from), pathOf(to)]); };
export const utimesSync = (path, atime, mtime) => {
  // Modulator sets both times to the original index's last whole second.
  const digits = new Date(mtime * 1000).toISOString().slice(0, 19).replace(/[^0-9]/g, '');
  execFileSync('touch', ['-t', `${digits.slice(0, 12)}.${digits.slice(12)}`, pathOf(path)], { env: { TZ: 'UTC0' } });
};
export const rmSync = path => {
  if (!temporary.delete(pathOf(path))) throw new Error('Expected a temporary Git directory');
  execFileSync('rm', ['-rf', '--', pathOf(path)]);
};

// Used only by Modulator's own review copies. The harness makes its copies itself.
const unsupported = name => () => { throw new Error(`${name} is not available in the embedded engine`); };
export const cpSync = unsupported('cpSync');
export const symlinkSync = unsupported('symlinkSync');
export default {};
