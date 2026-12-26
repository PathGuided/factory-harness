// Synchronous file access through the host. An import that is missing here stops
// the engine from loading, so an engine update cannot silently lose one.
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
  if (encoding) return check(host.readText(pathOf(path)), path);
  return Buffer.from(check(host.readBytes(pathOf(path)), path));
}

export function readdirSync(path, options) {
  const names = check(host.readdir(pathOf(path)), path);
  return options?.withFileTypes
    ? names.map(name => Object.assign(lstatSync(`${pathOf(path)}/${name}`), { name, parentPath: pathOf(path) }))
    : names;
}

export const realpathSync = path => check(host.realpath(pathOf(path)), path);
realpathSync.native = realpathSync;
export const readlinkSync = path => check(host.readlink(pathOf(path)), path);

export const mkdirSync = (path, options = {}) => {
  check(host.mkdir(pathOf(path), options.recursive === true, options.mode ?? 0o777), path);
};
export const writeFileSync = (path, data, options = {}) => {
  check(host.write(pathOf(path), String(data), options.flag ?? 'w', options.mode ?? 0o666), path);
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

export const mkdtempSync = prefix => {
  const path = `${prefix}${host.uuid().slice(0, 8)}`;
  check(host.mkdirOwn(path), path);
  return path;
};
export const copyFileSync = (from, to) => { check(host.copy(pathOf(from), pathOf(to)), from); };
export const utimesSync = (path, atime, mtime) => { check(host.setTime(pathOf(path), mtime), path); };
export const rmSync = (path, options = {}) => { check(host.removeAll(pathOf(path), options.force === true), path); };

// Used only by Modulator's own review copies. The harness makes its copies itself.
const unsupported = name => () => { throw new Error(`${name} is not available in the embedded engine`); };
export const cpSync = unsupported('cpSync');
export const symlinkSync = unsupported('symlinkSync');
export default {};
