export const constants = { signals: {} };
export const homedir = () => process.env.HOME ?? '/';
export const tmpdir = () => process.env.TMPDIR ?? '/tmp';
