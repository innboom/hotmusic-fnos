const fs = require('fs');
const path = require('path');
const zlib = require('zlib');

const rootDir = path.resolve(__dirname, '..');
const fpkDir = path.join(rootDir, 'fpk');
const cmdDir = path.join(fpkDir, 'cmd');
const uiImgDir = path.join(fpkDir, 'app', 'ui', 'images');

fs.mkdirSync(cmdDir, { recursive: true });
fs.mkdirSync(uiImgDir, { recursive: true });

function writeLf(filePath, content) {
  const normalized = content.replace(/\r\n/g, '\n');
  fs.writeFileSync(filePath, Buffer.from(normalized, 'utf8'));
}

// -----------------------------------------------------------------------------
// 1. Feiniu App Center cmd/* lifecycle scripts (strict LF line endings)
// -----------------------------------------------------------------------------
const commonSh = `#!/bin/bash
set -uo pipefail

APPNAME="hotmusic-fnos"
UNIT="hotmusic-fnos.service"
UNIT_FILE="/etc/systemd/system/\${UNIT}"
APP_ROOT="$(cd "\$(dirname "\${BASH_SOURCE[0]}")/.." && pwd)"

BIN_PATH=""
for _cand in "\${TRIM_APPDEST:-}/bin/hotmusic-fnos" "\${APP_ROOT}/target/bin/hotmusic-fnos" "\${APP_ROOT}/app/bin/hotmusic-fnos" "\${APP_ROOT}/bin/hotmusic-fnos"; do
    if [ -n "\${_cand}" ] && [ -f "\${_cand}" ]; then
        chmod +x "\${_cand}" 2>/dev/null || true
        BIN_PATH="\$(cd "\$(dirname "\${_cand}")" && pwd)/hotmusic-fnos"
        break
    fi
done
unset _cand

DATA_DIR="\${TRIM_PKGVAR:-\${APP_ROOT}/var}"
mkdir -p "\${DATA_DIR}" 2>/dev/null || true
GATEWAY_SOCK="\${APP_ROOT}/hotmusic-fnos.sock"
LOG_FILE="\${DATA_DIR}/hotmusic-fnos.log"

hotmusic_fail() {
    if [ -n "\${TRIM_TEMP_LOGFILE:-}" ]; then
        echo "$1" > "\${TRIM_TEMP_LOGFILE}" 2>/dev/null || true
    fi
    echo "[hotmusic-fnos] $1" >&2
    exit 1
}

write_systemd_unit() {
    [ -n "\${BIN_PATH}" ] || hotmusic_fail "未找到主程序二进制文件 hotmusic-fnos"
    cat > "\${UNIT_FILE}" <<EOF
[Unit]
Description=HotMusic Lossless Extension for Feiniu Music
After=network.target

[Service]
Type=simple
User=root
WorkingDirectory=\${DATA_DIR}
ExecStart=\${BIN_PATH} serve --data-dir \${DATA_DIR} --gateway-sock \${GATEWAY_SOCK} --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket
ExecStopPost=-\${BIN_PATH} restore --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload >> "\${LOG_FILE}" 2>&1 || true
}
`;

const mainSh = `#!/bin/bash
set -uo pipefail
SELF_DIR="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
. "\${SELF_DIR}/_common"

case "\${1:-}" in
    start)
        write_systemd_unit
        systemctl enable "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        if ! systemctl restart "\${UNIT}" >> "\${LOG_FILE}" 2>&1; then
            hotmusic_fail "启动服务失败，请检查 \${LOG_FILE}"
        fi
        # 兼容部分 fnOS 版本从 target 目录寻址 gatewaySocket
        if [ -n "\${TRIM_APPDEST:-}" ] && [ "\${TRIM_APPDEST}" != "\${APP_ROOT}" ]; then
            ln -sf "\${GATEWAY_SOCK}" "\${TRIM_APPDEST}/hotmusic-fnos.sock" 2>/dev/null || true
        fi
        if [ -d "\${APP_ROOT}/target" ] && [ "\$(readlink -f "\${APP_ROOT}/target" 2>/dev/null)" != "\$(readlink -f "\${APP_ROOT}" 2>/dev/null)" ]; then
            ln -sf "\${GATEWAY_SOCK}" "\${APP_ROOT}/target/hotmusic-fnos.sock" 2>/dev/null || true
        fi
        exit 0
        ;;
    stop)
        systemctl stop "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        systemctl disable "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        if [ -n "\${BIN_PATH}" ]; then
            "\${BIN_PATH}" restore --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket >> "\${LOG_FILE}" 2>&1 || true
        fi
        rm -f "\${GATEWAY_SOCK}" 2>/dev/null || true
        exit 0
        ;;
    status)
        if systemctl is-active --quiet "\${UNIT}"; then
            exit 0
        fi
        exit 3
        ;;
    *)
        exit 1
        ;;
esac
`;

const installInitSh = `#!/bin/bash
exit 0
`;

const installCallbackSh = `#!/bin/bash
set -uo pipefail
SELF_DIR="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
. "\${SELF_DIR}/_common"

# 若存在上次卸载或升级保留的配置备份，优先恢复
BACKUP_KEEP="/var/lib/hotmusic-fnos-keep"
if [ -d "\${BACKUP_KEEP}" ] && [ ! -f "\${DATA_DIR}/fnos-settings.json" ]; then
    cp -a "\${BACKUP_KEEP}/." "\${DATA_DIR}/" 2>/dev/null || true
fi

SETTINGS_FILE="\${DATA_DIR}/fnos-settings.json"
WIZ_QUALITY="\${wizard_default_quality:-臻品母带}"
WIZ_DIR="\${wizard_save_dir:-}"
WIZ_START="\${wizard_start_now:-true}"
WIZ_CLEAR="\${wizard_clear_after_download:-true}"

CLEAR_BOOL="true"
case "\${WIZ_CLEAR}" in
    false|False|FALSE|0|no)
        CLEAR_BOOL="false"
        ;;
esac

# 若首次安装无配置文件，生成初始 JSON（默认酷我音源，其余三家与每日推荐登录后启用）
if [ ! -f "\${SETTINGS_FILE}" ]; then
    ESC_Q="\$(printf '%s' "\${WIZ_QUALITY}" | sed 's/\\\\/\\\\\\\\/g; s/"/\\\\"/g')"
    ESC_D="\$(printf '%s' "\${WIZ_DIR}" | sed 's/\\\\/\\\\\\\\/g; s/"/\\\\"/g')"
    cat > "\${SETTINGS_FILE}" <<EOF
{
  "saveDir": "\${ESC_D}",
  "defaultQuality": "\${ESC_Q}",
  "autoDowngrade": true,
  "enabledPlatforms": ["kuwo"],
  "saveOnFavorite": true,
  "saveOnPlay": false,
  "showSourcePrefix": true,
  "namingTemplate": "{song} - {artist}",
  "artistSeparator": "、",
  "writeMetadata": true,
  "downloadLrc": false,
  "duplicateStrategy": "cancel",
  "maxConcurrent": 3,
  "searchLimitPerPlatform": 15,
  "feiniuSearchDeepPage": true,
  "feiniuSearchResultLimit": 60,
  "dailyRecommendEnabled": true,
  "dailyRecommendPlatform": "",
  "enableDownloadPlaylist": true,
  "saveOnAddToPlaylist": false,
  "clearAfterDownload": \${CLEAR_BOOL}
}
EOF
fi

write_systemd_unit

case "\${WIZ_START}" in
    true|True|TRUE|1|yes)
        bash "\${SELF_DIR}/main" start
        ;;
    *)
        ;;
esac

exit 0
`;

const uninstallInitSh = `#!/bin/bash
set -uo pipefail
SELF_DIR="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
. "\${SELF_DIR}/_common"

# 先停止服务并无损还原官方飞牛音乐 Socket
systemctl stop "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
systemctl disable "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
if [ -n "\${BIN_PATH}" ]; then
    "\${BIN_PATH}" restore --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket >> "\${LOG_FILE}" 2>&1 || true
fi
rm -f "\${UNIT_FILE}" "\${GATEWAY_SOCK}" 2>/dev/null || true
systemctl daemon-reload 2>/dev/null || true

# 备份用户设置与平台登录凭据至 /var/lib/hotmusic-fnos-keep（重装时自动继承，不删用户已下载歌曲）
BACKUP_KEEP="/var/lib/hotmusic-fnos-keep"
mkdir -p "\${BACKUP_KEEP}" 2>/dev/null || true
for f in fnos-settings.json qq-credentials.json netease-credentials.json kugou-credentials.json track-registry.json playlist-extras.json daily-recommend-cache.json; do
    if [ -f "\${DATA_DIR}/\${f}" ]; then
        cp -a "\${DATA_DIR}/\${f}" "\${BACKUP_KEEP}/" 2>/dev/null || true
    fi
done

exit 0
`;

const uninstallCallbackSh = `#!/bin/bash
exit 0
`;

const upgradeInitSh = `#!/bin/bash
set -uo pipefail
SELF_DIR="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
. "\${SELF_DIR}/_common"

BACKUP_UPG="/tmp/hotmusic-fnos-upgrade-bak"
rm -rf "\${BACKUP_UPG}" 2>/dev/null || true
mkdir -p "\${BACKUP_UPG}" 2>/dev/null || true
for f in fnos-settings.json qq-credentials.json netease-credentials.json kugou-credentials.json tasks.json track-registry.json playlist-extras.json daily-recommend-cache.json; do
    if [ -f "\${DATA_DIR}/\${f}" ]; then
        cp -a "\${DATA_DIR}/\${f}" "\${BACKUP_UPG}/" 2>/dev/null || true
    fi
done

bash "\${SELF_DIR}/main" stop || true
exit 0
`;

const upgradeCallbackSh = `#!/bin/bash
set -uo pipefail
SELF_DIR="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
. "\${SELF_DIR}/_common"

BACKUP_UPG="/tmp/hotmusic-fnos-upgrade-bak"
if [ -d "\${BACKUP_UPG}" ]; then
    cp -a "\${BACKUP_UPG}/." "\${DATA_DIR}/" 2>/dev/null || true
    rm -rf "\${BACKUP_UPG}" 2>/dev/null || true
fi

bash "\${SELF_DIR}/main" start
exit 0
`;

const noopSh = `#!/bin/bash
exit 0
`;

const scripts = {
  '_common': commonSh,
  'main': mainSh,
  'install_init': installInitSh,
  'install_callback': installCallbackSh,
  'uninstall_init': uninstallInitSh,
  'uninstall_callback': uninstallCallbackSh,
  'upgrade_init': upgradeInitSh,
  'upgrade_callback': upgradeCallbackSh,
  'config_init': noopSh,
  'config_callback': noopSh,
};

for (const [name, content] of Object.entries(scripts)) {
  writeLf(path.join(cmdDir, name), content);
}
console.log('Generated 10 LF lifecycle scripts in fpk/cmd/');

// -----------------------------------------------------------------------------
// 2. Pure Node.js PNG icon generator (64x64 and 256x256 RGBA PNG)
// -----------------------------------------------------------------------------
const crcTable = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const typeBuf = Buffer.from(type, 'ascii');
  const lenBuf = Buffer.alloc(4);
  lenBuf.writeUInt32BE(data.length, 0);
  const crcInput = Buffer.concat([typeBuf, data]);
  const crcBuf = Buffer.alloc(4);
  crcBuf.writeUInt32BE(crc32(crcInput), 0);
  return Buffer.concat([lenBuf, typeBuf, data, crcBuf]);
}

function clamp(v, lo, hi) {
  return v < lo ? lo : (v > hi ? hi : v);
}

function smoothstep(e0, e1, x) {
  const t = clamp((x - e0) / (e1 - e0), 0, 1);
  return t * t * (3 - 2 * t);
}

function sdRoundBox(px, py, bx, by, r) {
  const qx = Math.abs(px) - bx + r;
  const qy = Math.abs(py) - by + r;
  return Math.hypot(Math.max(qx, 0), Math.max(qy, 0)) + Math.min(Math.max(qx, qy), 0) - r;
}

function sdCapsule(px, py, ax, ay, bx, by, r) {
  const pax = px - ax;
  const pay = py - ay;
  const bax = bx - ax;
  const bay = by - ay;
  const h = clamp((pax * bax + pay * bay) / (bax * bax + bay * bay), 0, 1);
  return Math.hypot(pax - bax * h, pay - bay * h) - r;
}

function generateIconPng(size) {
  const raw = Buffer.alloc(size * (1 + size * 4));
  const aa = 1.1 / size;

  // Minimalist 5-bar symmetric lossless audio waveform (subtle H-wave silhouette)
  const bars = [
    { x: -0.235, h: 0.075 },
    { x: -0.1175, h: 0.220 },
    { x: 0.0, h: 0.125 },
    { x: 0.1175, h: 0.220 },
    { x: 0.235, h: 0.075 },
  ];
  const barRadius = 0.036;

  for (let y = 0; y < size; y++) {
    const rowOff = y * (1 + size * 4);
    raw[rowOff] = 0; // filter: None
    const ny = (y + 0.5) / size - 0.5;
    const gy = ny + 0.5;

    for (let x = 0; x < size; x++) {
      const pxOff = rowOff + 1 + x * 4;
      const nx = (x + 0.5) / size - 0.5;

      // Full-bleed smooth rounded square with sub-pixel anti-aliasing
      const dBg = sdRoundBox(nx, ny, 0.5, 0.5, 0.225);
      const bgAlpha = 1 - smoothstep(-aa, aa, dBg);
      if (bgAlpha <= 0) {
        raw[pxOff] = 0;
        raw[pxOff + 1] = 0;
        raw[pxOff + 2] = 0;
        raw[pxOff + 3] = 0;
        continue;
      }

      // Clean matte slate-obsidian vertical gradient (#232732 -> #111319)
      let r = 35 - 18 * gy;
      let g = 39 - 20 * gy;
      let b = 50 - 25 * gy;

      // Subtle flush inner rim sheen so the icon stays defined on dark fnOS wallpapers
      const innerEdge = clamp(1 + dBg / (1.5 / size), 0, 1);
      const sheen = innerEdge * (0.14 * (1 - 0.6 * gy));
      r += (255 - r) * sheen;
      g += (255 - g) * sheen;
      b += (255 - b) * sheen;

      // Crisp pure-white anti-aliased waveform capsules
      let dFg = 1e9;
      for (let i = 0; i < bars.length; i++) {
        const bar = bars[i];
        const d = sdCapsule(nx, ny, bar.x, -bar.h, bar.x, bar.h, barRadius);
        if (d < dFg) dFg = d;
      }
      const fgMask = 1 - smoothstep(-aa, aa, dFg);

      r = r * (1 - fgMask) + 255 * fgMask;
      g = g * (1 - fgMask) + 255 * fgMask;
      b = b * (1 - fgMask) + 255 * fgMask;

      raw[pxOff] = Math.round(clamp(r, 0, 255));
      raw[pxOff + 1] = Math.round(clamp(g, 0, 255));
      raw[pxOff + 2] = Math.round(clamp(b, 0, 255));
      raw[pxOff + 3] = Math.round(bgAlpha * 255);
    }
  }

  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0);
  ihdr.writeUInt32BE(size, 4);
  ihdr[8] = 8;  // bit depth
  ihdr[9] = 6;  // RGBA
  ihdr[10] = 0;
  ihdr[11] = 0;
  ihdr[12] = 0;

  const idat = zlib.deflateSync(raw, { level: 9 });
  const sig = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  return Buffer.concat([
    sig,
    pngChunk('IHDR', ihdr),
    pngChunk('IDAT', idat),
    pngChunk('IEND', Buffer.alloc(0)),
  ]);
}

const png64 = generateIconPng(64);
const png256 = generateIconPng(256);

fs.writeFileSync(path.join(fpkDir, 'ICON.PNG'), png64);
fs.writeFileSync(path.join(fpkDir, 'ICON_256.PNG'), png256);
fs.writeFileSync(path.join(uiImgDir, 'icon_64.png'), png64);
fs.writeFileSync(path.join(uiImgDir, 'icon_256.png'), png256);
console.log(`Generated PNG icons: 64x64 (${png64.length}B), 256x256 (${png256.length}B)`);
