// Imported by Modulator's Node-only witness runner; not invoked in the embedded engine.
export function createInterface() {
  throw new Error('readline.createInterface is not available in the embedded engine');
}

export default { createInterface };
