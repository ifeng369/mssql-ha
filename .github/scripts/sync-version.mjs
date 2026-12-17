// Sync project versions from the release tag before building installers.
import fs from 'node:fs';

const raw = (process.argv[2] || '').trim();
const match = /^v?(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)$/.exec(raw);
if (!match) {
  console.error(`Invalid release tag: ${raw}`);
  process.exit(1);
}
const version = match[1];
const root = process.cwd();
const read = (p) => fs.readFileSync(`${root}/${p}`, 'utf8');
const write = (p, text) => fs.writeFileSync(`${root}/${p}`, text);

function syncToml(path) {
  const text = read(path);
  if (!/^version\s*=\s*"[^"]+"/m.test(text)) throw new Error(`version not found in ${path}`);
  write(path, text.replace(/^version\s*=\s*"[^"]+"/m, `version = "${version}"`));
}

function syncJson(path, update) {
  const data = JSON.parse(read(path));
  update(data);
  write(path, `${JSON.stringify(data, null, 2)}\n`);
}

syncToml('ha-agent/Cargo.toml');
syncToml('ha-console/src-tauri/Cargo.toml');
syncJson('ha-console/src-tauri/tauri.conf.json', (data) => { data.version = version; });
syncJson('ha-console/web/package.json', (data) => { data.version = version; });
syncJson('ha-console/web/package-lock.json', (data) => {
  data.version = version;
  if (data.packages?.['']) data.packages[''].version = version;
});
console.log(`Synced project versions to ${version}`);
