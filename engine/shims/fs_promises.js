// Async wrappers over the embedded synchronous fs shim (imported by Modulator's Pi host helpers).
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs';

export const mkdir = async (path, options) => mkdirSync(path, options);
export const mkdtemp = async prefix => mkdtempSync(prefix);
export const readFile = async (path, options) => readFileSync(path, options);
export const realpath = async path => realpathSync(path);
export const rm = async (path, options) => rmSync(path, options);
export const stat = async (path, options) => statSync(path, options);
export const writeFile = async (path, data, options) => writeFileSync(path, data, options);
export const cp = async () => { throw new Error('fs/promises.cp is not available in the embedded engine'); };

export default { cp, mkdir, mkdtemp, readFile, realpath, rm, stat, writeFile };
