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

function generateIconPng(size) {
  const raw = Buffer.alloc(size * (1 + size * 4));
  const rCorner = size * 0.22;

  function insideRoundedRect(x, y) {
    const cx = Math.min(Math.max(x, rCorner), size - 1 - rCorner);
    const cy = Math.min(Math.max(y, rCorner), size - 1 - rCorner);
    const dx = x - cx;
    const dy = y - cy;
    return (dx * dx + dy * dy) <= (rCorner * rCorner);
  }

  // Draw sleek blue-indigo rounded square + white double-beamed eighth note
  for (let y = 0; y < size; y++) {
    const rowOff = y * (1 + size * 4);
    raw[rowOff] = 0; // filter: None
    const ny = y / size;
    for (let x = 0; x < size; x++) {
      const pxOff = rowOff + 1 + x * 4;
      const nx = x / size;
      if (!insideRoundedRect(x, y)) {
        raw[pxOff] = 0; raw[pxOff + 1] = 0; raw[pxOff + 2] = 0; raw[pxOff + 3] = 0;
        continue;
      }
      // Background gradient: deep royal blue -> vibrant cyan-violet
      let r = Math.round(30 + 55 * nx + 20 * (1 - ny));
      let g = Math.round(75 + 85 * (1 - ny));
      let b = Math.round(215 + 35 * ny);

      // Subtle inner glow ring
      const cdx = nx - 0.5, cdy = ny - 0.5;
      const distCenter = Math.sqrt(cdx * cdx + cdy * cdy);
      if (Math.abs(distCenter - 0.36) < 0.015) {
        r = Math.min(255, r + 40);
        g = Math.min(255, g + 45);
        b = Math.min(255, b + 25);
      }

      // White musical note geometry (normalized 0..1)
      let isNote = false;
      // Left note head around (0.34, 0.67)
      const lh = ((nx - 0.33) / 0.095) ** 2 + ((ny - 0.68) / 0.075) ** 2;
      // Right note head around (0.63, 0.62)
      const rh = ((nx - 0.62) / 0.095) ** 2 + ((ny - 0.63) / 0.075) ** 2;
      if (lh <= 1.0 || rh <= 1.0) isNote = true;
      // Left vertical stem: x in [0.39, 0.435], y in [0.28, 0.68]
      if (nx >= 0.385 && nx <= 0.435 && ny >= 0.28 && ny <= 0.68) isNote = true;
      // Right vertical stem: x in [0.675, 0.725], y in [0.23, 0.63]
      if (nx >= 0.675 && nx <= 0.725 && ny >= 0.23 && ny <= 0.63) isNote = true;
      // Top slanted beam connecting (0.385, 0.28) to (0.725, 0.23)
      if (nx >= 0.385 && nx <= 0.725) {
        const beamY = 0.28 - ((nx - 0.385) / (0.725 - 0.385)) * 0.05;
        if (ny >= beamY && ny <= beamY + 0.085) isNote = true;
      }

      if (isNote) {
        r = 255; g = 255; b = 255;
      }

      raw[pxOff] = r;
      raw[pxOff + 1] = g;
      raw[pxOff + 2] = b;
      raw[pxOff + 3] = 255;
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
