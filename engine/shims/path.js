// POSIX paths only.
export const sep = '/';
export const delimiter = ':';

function simplify(path, absolute) {
  const parts = [];
  for (const part of path.split('/')) {
    if (!part || part === '.') continue;
    if (part !== '..') parts.push(part);
    else if (parts.length && parts.at(-1) !== '..') parts.pop();
    else if (!absolute) parts.push('..');
  }
  return parts.join('/');
}

export const isAbsolute = path => path.startsWith('/');

export function normalize(path) {
  if (!path) return '.';
  const absolute = isAbsolute(path);
  let result = simplify(path, absolute);
  if (!result && !absolute) result = '.';
  if (result && path.endsWith('/')) result += '/';
  return absolute ? `/${result}` : result;
}

export function join(...parts) {
  return normalize(parts.filter(Boolean).join('/'));
}

export function resolve(...parts) {
  let path = '';
  for (let i = parts.length - 1; i >= 0 && !isAbsolute(path); i--) {
    if (parts[i]) path = path ? `${parts[i]}/${path}` : parts[i];
  }
  if (!isAbsolute(path)) path = `${__host.cwd()}/${path}`;
  return `/${simplify(path, true)}`;
}

export function dirname(path) {
  const trimmed = path.replace(/(?<=.)\/+$/, '');
  const cut = trimmed.lastIndexOf('/');
  if (cut < 0) return '.';
  return trimmed.slice(0, cut).replace(/\/+$/, '') || '/';
}

export function basename(path, suffix) {
  const trimmed = path.replace(/\/+$/, '');
  const base = trimmed.slice(trimmed.lastIndexOf('/') + 1);
  return suffix && base !== suffix && base.endsWith(suffix) ? base.slice(0, -suffix.length) : base;
}

export function extname(path) {
  const base = basename(path);
  const dot = base.lastIndexOf('.');
  return dot <= 0 ? '' : base.slice(dot);
}

export function relative(from, to) {
  const a = resolve(from).split('/').filter(Boolean);
  const b = resolve(to).split('/').filter(Boolean);
  let shared = 0;
  while (shared < a.length && shared < b.length && a[shared] === b[shared]) shared++;
  return [...a.slice(shared).map(() => '..'), ...b.slice(shared)].join('/');
}

export const posix = { sep, delimiter, isAbsolute, normalize, join, resolve, dirname, basename, extname, relative };

/** The engine only asks whether a stored path is an absolute Windows path. */
export const win32 = { sep: '\\', isAbsolute: path => /^(?:[A-Za-z]:)?[\\/]/.test(path) };
posix.posix = posix;
posix.win32 = win32;
export default posix;
