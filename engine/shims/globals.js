// The parts of Node's globals that the bundled engine uses.
// `__host` is provided by src/engine.rs.
{
  const host = globalThis.__host;

  // Compaction inspects files opportunistically, including untracked build outputs.
  // Limit the number of file reads even when the Git diff lists thousands of paths.
  globalThis.__shorten = async (shorten, input) => {
    host.compaction = { remaining: 64, workbench: input.workbenchDir ?? null };
    try {
      const result = await shorten(input);
      // A clipped hunk may end between the two UTF-16 units of one character.
      for (const block of result?.inserted[0].content ?? []) {
        if (typeof block.text === 'string') block.text = block.text.toWellFormed();
      }
      return result;
    } finally {
      delete host.compaction;
    }
  };

  class Buffer extends Uint8Array {
    static from(value, encoding) {
      const bytes = typeof value !== 'string' ? value
        : encoding === 'latin1' ? Array.from(value, char => char.charCodeAt(0) & 0xff) : host.encode(value);
      const buffer = new Buffer(bytes.length);
      buffer.set(bytes);
      return buffer;
    }
    static alloc(size) { return new Buffer(size); }
    static isBuffer(value) { return value instanceof Buffer; }
    static byteLength(value) { return typeof value === 'string' ? host.byteLength(value) : value.byteLength; }
    static concat(parts) {
      const buffer = new Buffer(parts.reduce((size, part) => size + part.length, 0));
      let offset = 0;
      for (const part of parts) {
        buffer.set(part, offset);
        offset += part.length;
      }
      return buffer;
    }
    toString(encoding = 'utf8', start = 0, end = this.length) {
      const bytes = Array.from(this.subarray(start, end));
      if (encoding === 'hex') return bytes.map(byte => byte.toString(16).padStart(2, '0')).join('');
      if (encoding === 'latin1') return bytes.map(byte => String.fromCharCode(byte)).join('');
      if (encoding !== 'utf8' && encoding !== 'utf-8') throw new Error(`Unsupported encoding: ${encoding}`);
      return host.decode(bytes);
    }
  }
  globalThis.Buffer = Buffer;
  globalThis.TextEncoder = class {
    encode(text) { return Buffer.from(text); }
    /** Write as many whole characters as fit. `read` counts UTF-16 units. */
    encodeInto(text, target) {
      let read = 0;
      let written = 0;
      for (const char of text) {
        const bytes = host.encode(char);
        if (written + bytes.length > target.length) break;
        target.set(bytes, written);
        written += bytes.length;
        read += char.length;
      }
      return { read, written };
    }
  };

  globalThis.structuredClone = value => {
    const seen = new Map();
    const copy = item => {
      if (typeof item === 'function' || typeof item === 'symbol') throw new TypeError('Value could not be cloned');
      if (item === null || typeof item !== 'object') return item;
      if (seen.has(item)) return seen.get(item);
      if (item instanceof Date) return new Date(item);
      if (item instanceof RegExp) return new RegExp(item.source, item.flags);
      if (item instanceof Set || item instanceof Map) {
        const into = item instanceof Set ? new Set() : new Map();
        seen.set(item, into);
        if (item instanceof Set) for (const entry of item) into.add(copy(entry));
        else for (const [key, entry] of item) into.set(copy(key), copy(entry));
        return into;
      }
      const into = Array.isArray(item) ? new Array(item.length) : {};
      seen.set(item, into);
      for (const key of Object.keys(item)) into[key] = copy(item[key]);
      return into;
    };
    return copy(value);
  };

  globalThis.process = {
    env: host.env(), platform: host.platform, arch: host.arch, version: host.nodeVersion, pid: host.pid,
    // The host already queried the shell user's node for the start facts.
    execPath: 'node', versions: {}, cwd: () => host.cwd(),
    stderr: { write: text => host.warn(String(text)) }, stdout: { write: text => host.warn(String(text)) },
  };
  globalThis.console = { log: (...parts) => host.warn(parts.join(' ')) };
  console.warn = console.error = console.info = console.log;

  // A timer never fires, because the harness enforces every time limit. If code waits
  // for one, the call into the engine fails instead of hanging.
  globalThis.setTimeout = () => 0;
  globalThis.clearTimeout = () => {};
  globalThis.AbortController = class {
    constructor() { this.signal = { aborted: false, addEventListener() {}, removeEventListener() {}, throwIfAborted() {} }; }
    abort(reason) { Object.assign(this.signal, { aborted: true, reason }); }
  };

  /** File URLs only. */
  globalThis.URL = class {
    constructor(url, base) {
      const text = String(url);
      if (text.startsWith('file://')) this.pathname = text.slice(7);
      else {
        const parts = String(base).slice(7).split('/').slice(0, -1);
        for (const part of text.split('/')) {
          if (part === '..') parts.pop();
          else if (part !== '.') parts.push(part);
        }
        this.pathname = parts.join('/');
      }
      this.protocol = 'file:';
      this.href = `file://${this.pathname}`;
    }
    toString() { return this.href; }
  };
}
