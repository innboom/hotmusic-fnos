const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const crypto = require('crypto');

// Normalize LF on all text metadata files in fpk/ before or after fnpack
const rootDir = path.resolve(__dirname, '..');
const textFiles = [
  'fpk/manifest',
  'fpk/app/ui/config',
  'fpk/config/privilege',
  'fpk/config/resource',
  'fpk/wizard/install',
];
for (const rel of textFiles) {
  const p = path.join(rootDir, rel);
  if (fs.existsSync(p)) {
    const clean = fs.readFileSync(p, 'utf8').replace(/\r\n/g, '\n');
    fs.writeFileSync(p, Buffer.from(clean, 'utf8'));
  }
}

function writeOctalField(buf, offset, length, value) {
  const str = value.toString(8).padStart(length - 1, '0') + '\0';
  buf.write(str, offset, length, 'ascii');
}

function updateTarChecksum(hdr) {
  // Fill checksum field [148..156) with 8 spaces first
  hdr.fill(0x20, 148, 156);
  let sum = 0;
  for (let i = 0; i < 512; i++) sum += hdr[i];
  const chk = sum.toString(8).padStart(6, '0') + '\0 ';
  hdr.write(chk, 148, 8, 'ascii');
}

function parseTarEntries(buf) {
  const entries = [];
  let off = 0;
  while (off + 512 <= buf.length) {
    const hdr = Buffer.from(buf.subarray(off, off + 512));
    if (hdr.every(b => b === 0)) {
      off += 512;
      continue;
    }
    const name = hdr.toString('utf8', 0, 100).replace(/\0.*$/, '');
    const sizeOct = hdr.toString('ascii', 124, 136).replace(/\0.*$/, '').trim();
    const size = parseInt(sizeOct || '0', 8);
    const typeFlag = String.fromCharCode(hdr[156] || 48);
    const data = Buffer.from(buf.subarray(off + 512, off + 512 + size));
    entries.push({ hdr, name, size, typeFlag, data });
    off += 512 + Math.ceil(size / 512) * 512;
  }
  return entries;
}

function buildTar(entries) {
  const chunks = [];
  for (const e of entries) {
    writeOctalField(e.hdr, 100, 8, e.mode);
    writeOctalField(e.hdr, 108, 8, 0); // uid = 0 (root)
    writeOctalField(e.hdr, 116, 8, 0); // gid = 0 (root)
    writeOctalField(e.hdr, 124, 12, e.data.length);
    updateTarChecksum(e.hdr);
    chunks.push(e.hdr);
    if (e.data.length > 0) {
      chunks.push(e.data);
      const rem = e.data.length % 512;
      if (rem !== 0) {
        chunks.push(Buffer.alloc(512 - rem, 0));
      }
    }
  }
  // Standard end-of-archive: two 512-byte zero blocks
  chunks.push(Buffer.alloc(1024, 0));
  return Buffer.concat(chunks);
}

const fpkPath = process.argv[2];
if (!fpkPath) {
  console.log('Normalized LF on fpk text metadata files.');
  process.exit(0);
}

const fpkRaw = fs.readFileSync(fpkPath);
const outerTarBuf = zlib.gunzipSync(fpkRaw);
const outerEntries = parseTarEntries(outerTarBuf);

// 1. Fix inner app.tgz permissions
const appTgzEntry = outerEntries.find(e => e.name === 'app.tgz');
if (!appTgzEntry) throw new Error('Missing app.tgz inside .fpk');

const innerEntries = parseTarEntries(zlib.gunzipSync(appTgzEntry.data));
for (const ie of innerEntries) {
  const isExec = ie.typeFlag === '5' || ie.name.startsWith('bin/');
  ie.mode = isExec ? 0o755 : 0o644;
}
const fixedInnerTar = buildTar(innerEntries);
const fixedAppTgz = zlib.gzipSync(fixedInnerTar, { level: 9 });
const newAppMd5 = crypto.createHash('md5').update(fixedAppTgz).digest('hex');
appTgzEntry.data = fixedAppTgz;

// 2. Update manifest checksum (LF normalized) and outer tar permissions
for (const oe of outerEntries) {
  if (oe.name === 'manifest') {
    let text = oe.data.toString('utf8').replace(/\r\n/g, '\n');
    text = text.replace(/^checksum\s*=.*$/m, `checksum              = ${newAppMd5}`);
    oe.data = Buffer.from(text, 'utf8');
  }
  const isExec = oe.typeFlag === '5' || (oe.name.startsWith('cmd/') && oe.name !== 'cmd');
  oe.mode = isExec ? 0o755 : 0o644;
}

const fixedOuterTar = buildTar(outerEntries);
const fixedFpk = zlib.gzipSync(fixedOuterTar, { level: 9 });
fs.writeFileSync(fpkPath, fixedFpk);

console.log(`Fixed POSIX permissions & checksum on ${fpkPath}`);
console.log(`  app.tgz new MD5: ${newAppMd5}`);
console.log(`  final .fpk size: ${fixedFpk.length} bytes`);
