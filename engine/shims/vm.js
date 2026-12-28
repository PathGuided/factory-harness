export class Script {
  constructor(code) {
    // Parse syntax without executing.
    new Function(String(code));
  }
}

export default { Script };
