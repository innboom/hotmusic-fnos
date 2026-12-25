const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const crypto = require('crypto');

const rootDir = path.resolve(__dirname, '..');
const fpkDir = path.join(rootDir, 'fpk');
const cargoTomlPath = path.join(rootDir, 'crates', 'hotmusic-fnos', 'Cargo.toml');
const manifestPath = path.join(fpkDir, 'manifest');

// Support `--bump`, `--platform x86|arm`, `--bin <elf-path>`, and optional positional output path
const cliArgs = process.argv.slice(2);
let wantBump = false;
let rawPlatform = 'x86';
let customBinPath = '';
let positionalOut = '';

for (let i = 0; i < cliArgs.length; i++) {
  const a = cliArgs[i];
  if (a === '--bump') {
    wantBump = true;
  } else if (a === '--platform' && cliArgs[i + 1]) {
    rawPlatform = cliArgs[++i];
  } else if (a.startsWith('--platform=')) {
    rawPlatform = a.slice('--platform='.length);
  } else if (a === '--bin' && cliArgs[i + 1]) {
    customBinPath = cliArgs[++i];
  } else if (a.startsWith('--bin=')) {
    customBinPath = a.slice('--bin='.length);
  } else if (!a.startsWith('--') && !positionalOut) {
    positionalOut = a;
  }
}

function normalizeFnosPlatform(p) {
  const norm = String(p || '').trim().toLowerCase();
  if (norm === 'x86' || norm === 'x86_64' || norm === 'amd64') return 'x86';
  if (norm === 'arm' || norm === 'arm64' || norm === 'aarch64') return 'arm';
  throw new Error(`Unsupported fnOS platform "${p}" (expected "x86" or "arm")`);
}

const targetPlatform = normalizeFnosPlatform(rawPlatform);

if (wantBump) {
  const curManifest = fs.readFileSync(manifestPath, 'utf8');
  const m = curManifest.match(/^version\s*=\s*(\d+)\.(\d+)\.(\d+)/m);
  if (m) {
    const nextVer = `${m[1]}.${m[2]}.${Number(m[3]) + 1}`;
    fs.writeFileSync(
      manifestPath,
      curManifest.replace(/^version\s*=\s*\S+/m, `version               = ${nextVer}`),
      'utf8'
    );
    if (fs.existsSync(cargoTomlPath)) {
      const curCargo = fs.readFileSync(cargoTomlPath, 'utf8');
      fs.writeFileSync(
        cargoTomlPath,
        curCargo.replace(/^version\s*=\s*"[^"]+"/m, `version = "${nextVer}"`),
        'utf8'
      );
    }
    console.log(`Bumped version -> ${nextVer}`);
  }
}

function writeOctalField(buf, offset, length, value) {
  const str = value.toString(8).padStart(length - 1, '0') + '\0';
  buf.write(str, offset, length, 'ascii');
}

function makeTarHeader(name, mode, size, mtimeSec, isDir) {
  const hdr = Buffer.alloc(512, 0);
  hdr.write(name, 0, Math.min(Buffer.byteLength(name), 100), 'utf8');
  writeOctalField(hdr, 100, 8, mode);
  writeOctalField(hdr, 108, 8, 0); // uid = 0
  writeOctalField(hdr, 116, 8, 0); // gid = 0
  writeOctalField(hdr, 124, 12, isDir ? 0 : size);
  writeOctalField(hdr, 136, 12, mtimeSec);
  hdr[156] = (isDir ? '5' : '0').charCodeAt(0);
  hdr.write('ustar\0', 257, 6, 'ascii');
  hdr.write('00', 263, 2, 'ascii');
  hdr.write('root', 265, 4, 'ascii');
  hdr.write('root', 297, 4, 'ascii');

  hdr.fill(0x20, 148, 156);
  let sum = 0;
  for (let i = 0; i < 512; i++) sum += hdr[i];
  const chk = sum.toString(8).padStart(6, '0') + '\0 ';
  hdr.write(chk, 148, 8, 'ascii');
  return hdr;
}

function buildTar(items) {
  const nowSec = Math.floor(Date.now() / 1000);
  const chunks = [];
  for (const item of items) {
    const data = item.isDir ? Buffer.alloc(0) : item.data;
    const hdr = makeTarHeader(item.name, item.mode, data.length, nowSec, !!item.isDir);
    chunks.push(hdr);
    if (!item.isDir && data.length > 0) {
      chunks.push(data);
      const rem = data.length % 512;
      if (rem !== 0) {
        chunks.push(Buffer.alloc(512 - rem, 0));
      }
    }
  }
  chunks.push(Buffer.alloc(1024, 0));
  return Buffer.concat(chunks);
}

function readLfBuffer(filePath) {
  const text = fs.readFileSync(filePath, 'utf8').replace(/\r\n/g, '\n');
  return Buffer.from(text, 'utf8');
}

function verifyElfArchitecture(binBuf, expectedPlatform, binSourcePath) {
  if (
    binBuf.length < 20 ||
    binBuf[0] !== 0x7f ||
    binBuf[1] !== 0x45 ||
    binBuf[2] !== 0x4c ||
    binBuf[3] !== 0x46
  ) {
    throw new Error(`Binary at ${binSourcePath} is not a valid Linux ELF executable`);
  }
  const eMachine = binBuf.readUInt16LE(18);
  // ELF e_machine: 62 (0x3e) = EM_X86_64, 183 (0xb7) = EM_AARCH64
  if (expectedPlatform === 'x86' && eMachine !== 62) {
    throw new Error(`ELF architecture mismatch for platform=x86: expected EM_X86_64 (62), got ${eMachine} (${binSourcePath})`);
  }
  if (expectedPlatform === 'arm' && eMachine !== 183) {
    throw new Error(`ELF architecture mismatch for platform=arm: expected EM_AARCH64 (183), got ${eMachine} (${binSourcePath})`);
  }
}

const resolvedBinPath = customBinPath
  ? path.resolve(process.cwd(), customBinPath)
  : path.join(fpkDir, 'app', 'bin', 'hotmusic-fnos');
const binBuffer = fs.readFileSync(resolvedBinPath);
verifyElfArchitecture(binBuffer, targetPlatform, resolvedBinPath);

// 1. Build inner app.tgz
const innerItems = [
  { name: 'LICENSE', mode: 0o644, data: fs.readFileSync(path.join(fpkDir, 'app', 'LICENSE')) },
  { name: 'NOTICE', mode: 0o644, data: fs.readFileSync(path.join(fpkDir, 'app', 'NOTICE')) },
  { name: 'bin', mode: 0o755, isDir: true },
  { name: 'bin/hotmusic-fnos', mode: 0o755, data: binBuffer },
  { name: 'ui', mode: 0o755, isDir: true },
  { name: 'ui/config', mode: 0o644, data: readLfBuffer(path.join(fpkDir, 'app', 'ui', 'config')) },
  { name: 'ui/images', mode: 0o755, isDir: true },
  { name: 'ui/images/icon_256.png', mode: 0o644, data: fs.readFileSync(path.join(fpkDir, 'app', 'ui', 'images', 'icon_256.png')) },
  { name: 'ui/images/icon_64.png', mode: 0o644, data: fs.readFileSync(path.join(fpkDir, 'app', 'ui', 'images', 'icon_64.png')) },
  { name: 'config', mode: 0o755, isDir: true },
  { name: 'config/privilege', mode: 0o644, data: readLfBuffer(path.join(fpkDir, 'config', 'privilege')) },
  { name: 'config/resource', mode: 0o644, data: readLfBuffer(path.join(fpkDir, 'config', 'resource')) },
];

const innerTar = buildTar(innerItems);
const appTgz = zlib.gzipSync(innerTar, { level: 9 });
const appMd5 = crypto.createHash('md5').update(appTgz).digest('hex');

// 2. Prepare manifest with target platform and updated checksum
let manifestText = fs.readFileSync(path.join(fpkDir, 'manifest'), 'utf8').replace(/\r\n/g, '\n').trimEnd();
if (/^platform\s*=/m.test(manifestText)) {
  manifestText = manifestText.replace(/^platform\s*=.*$/m, `platform              = ${targetPlatform}`);
} else {
  manifestText += `\nplatform              = ${targetPlatform}`;
}
if (/^checksum\s*=/m.test(manifestText)) {
  manifestText = manifestText.replace(/^checksum\s*=.*$/m, `checksum              = ${appMd5}`);
} else {
  manifestText += `\nchecksum              = ${appMd5}`;
}
manifestText += '\n';

const versionMatch = manifestText.match(/^version\s*=\s*(\S+)/m);
const version = versionMatch ? versionMatch[1] : '1.2.0';
const outPath = positionalOut || path.resolve(rootDir, '..', `hotmusic-fnos-${version}-${targetPlatform}.fpk`);

// 3. Build outer .fpk
const cmdFiles = [
  '_common',
  'config_callback',
  'config_init',
  'install_callback',
  'install_init',
  'main',
  'uninstall_callback',
  'uninstall_init',
  'upgrade_callback',
  'upgrade_init',
];

const outerItems = [
  { name: 'app.tgz', mode: 0o644, data: appTgz },
  { name: 'cmd', mode: 0o755, isDir: true },
  ...cmdFiles.map(f => ({
    name: `cmd/${f}`,
    mode: 0o755,
    data: readLfBuffer(path.join(fpkDir, 'cmd', f)),
  })),
  { name: 'config', mode: 0o755, isDir: true },
  { name: 'config/privilege', mode: 0o644, data: readLfBuffer(path.join(fpkDir, 'config', 'privilege')) },
  { name: 'config/resource', mode: 0o644, data: readLfBuffer(path.join(fpkDir, 'config', 'resource')) },
  { name: 'ICON.PNG', mode: 0o644, data: fs.readFileSync(path.join(fpkDir, 'ICON.PNG')) },
  { name: 'ICON_256.PNG', mode: 0o644, data: fs.readFileSync(path.join(fpkDir, 'ICON_256.PNG')) },
  { name: 'manifest', mode: 0o644, data: Buffer.from(manifestText, 'utf8') },
  { name: 'wizard', mode: 0o755, isDir: true },
  { name: 'wizard/install', mode: 0o644, data: readLfBuffer(path.join(fpkDir, 'wizard', 'install')) },
];

const outerTar = buildTar(outerItems);
const fpkBuf = zlib.gzipSync(outerTar, { level: 9 });
fs.mkdirSync(path.dirname(outPath), { recursive: true });
fs.writeFileSync(outPath, fpkBuf);

console.log(`Packaged ${outPath}`);
console.log(`  version:  ${version}`);
console.log(`  platform: ${targetPlatform}`);
console.log(`  app.tgz:  ${appTgz.length} bytes (MD5: ${appMd5})`);
console.log(`  fpk size: ${fpkBuf.length} bytes`);
