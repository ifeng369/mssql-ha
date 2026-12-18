import crypto from 'node:crypto';
import fs from 'node:fs';

const hexKey = (process.env.UPDATE_SIGNING_KEY || '').trim();
if (!/^[0-9a-fA-F]{64}$/.test(hexKey)) {
  console.error('UPDATE_SIGNING_KEY missing or invalid (need 64 hex chars raw Ed25519 seed)');
  process.exit(1);
}
const prefix = Buffer.from('302e020100300506032b657004220420', 'hex');
const key = crypto.createPrivateKey({
  key: Buffer.concat([prefix, Buffer.from(hexKey, 'hex')]),
  format: 'der',
  type: 'pkcs8',
});
const file = process.argv[2];
if (!file) { console.error('usage: sign-file.mjs <file>'); process.exit(1); }
const digest = crypto.createHash('sha256').update(fs.readFileSync(file)).digest();
process.stdout.write(crypto.sign(null, digest, key).toString('hex'));
