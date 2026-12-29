// Referenced by Bun's ESM wrapper and Modulator's Pi host loader (not invoked in the embedded engine).
export function createRequire() {
  return name => { throw new Error(`require(${JSON.stringify(name)}) is not available in the embedded engine`); };
}

export default { createRequire };
