export function createHash(name) {
  if (name !== 'sha256') throw new Error(`Unsupported hash: ${name}`);
  const parts = [];
  return {
    update(data) {
      parts.push(typeof data === 'string' ? Buffer.from(data) : data);
      return this;
    },
    digest(encoding) {
      if (encoding !== 'hex') throw new Error(`Unsupported digest encoding: ${encoding}`);
      return __host.sha256(Array.from(parts.length === 1 ? parts[0] : Buffer.concat(parts)));
    },
  };
}
export const randomUUID = () => __host.uuid();
