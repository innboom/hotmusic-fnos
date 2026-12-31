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
APP_ROOT="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")/.." && pwd)"
VAR_APP_ROOT="/var/apps/\${APPNAME}"
KEEP_DIR="/var/lib/hotmusic-fnos-keep"
PATHS_ENV="\${KEEP_DIR}/fnos-paths.env"

# 持久化并回读飞牛应用中心注入的真实卷路径，确保脱离应用中心环境变量调用或重启后仍能精准定位
if [ -f "\${PATHS_ENV}" ]; then
    . "\${PATHS_ENV}" 2>/dev/null || true
fi
if [ -n "\${TRIM_APPDEST:-}" ] || [ -n "\${TRIM_PKGVAR:-}" ]; then
    mkdir -p "\${KEEP_DIR}" 2>/dev/null || true
    {
        [ -n "\${TRIM_APPDEST:-}" ] && printf 'SAVED_TRIM_APPDEST=%q\\n' "\${TRIM_APPDEST}"
        [ -n "\${TRIM_PKGVAR:-}" ] && printf 'SAVED_TRIM_PKGVAR=%q\\n' "\${TRIM_PKGVAR}"
    } > "\${PATHS_ENV}.tmp" 2>/dev/null && mv -f "\${PATHS_ENV}.tmp" "\${PATHS_ENV}" 2>/dev/null || true
fi

# 解析应用真实 target 目录（即飞牛统一网关固定寻址 gatewaySocket 的目录：\${TRIM_APPDEST} / /var/apps/<app>/target）
TARGET_DIR=""
for _td in "\${TRIM_APPDEST:-}" "\${SAVED_TRIM_APPDEST:-}" "\${VAR_APP_ROOT}/target" "\${APP_ROOT}/target"; do
    if [ -n "\${_td}" ] && [ -d "\${_td}" ]; then
        TARGET_DIR="\$(cd "\${_td}" 2>/dev/null && pwd -P)" && [ -n "\${TARGET_DIR}" ] && break
    fi
done
if [ -z "\${TARGET_DIR}" ]; then
    for _td in /vol*/@appcenter/\${APPNAME}; do
        if [ -d "\${_td}" ]; then
            TARGET_DIR="\$(cd "\${_td}" 2>/dev/null && pwd -P)" && [ -n "\${TARGET_DIR}" ] && break
        fi
    done
fi
if [ -z "\${TARGET_DIR}" ]; then
    TARGET_DIR="\${APP_ROOT}"
fi
unset _td

# 确保统一网关工作进程可遍历进入 target 目录访问 Unix Socket
chmod 755 "\${TARGET_DIR}" 2>/dev/null || true

BIN_PATH=""
for _cand in \\
    "\${TARGET_DIR}/bin/hotmusic-fnos" \\
    "\${TRIM_APPDEST:-}/bin/hotmusic-fnos" \\
    "\${VAR_APP_ROOT}/target/bin/hotmusic-fnos" \\
    "\${APP_ROOT}/target/bin/hotmusic-fnos" \\
    "\${APP_ROOT}/app/bin/hotmusic-fnos" \\
    "\${APP_ROOT}/bin/hotmusic-fnos" \\
    /vol*/@appcenter/\${APPNAME}/bin/hotmusic-fnos; do
    if [ -n "\${_cand}" ] && [ -f "\${_cand}" ]; then
        chmod +x "\${_cand}" 2>/dev/null || true
        BIN_PATH="\$(cd "\$(dirname "\${_cand}")" && pwd -P)/hotmusic-fnos"
        break
    fi
done
unset _cand

DATA_DIR=""
for _dd in "\${TRIM_PKGVAR:-}" "\${SAVED_TRIM_PKGVAR:-}"; do
    if [ -n "\${_dd}" ]; then
        DATA_DIR="\${_dd}"
        break
    fi
done
if [ -z "\${DATA_DIR}" ] && [ -d "\${VAR_APP_ROOT}/var" ]; then
    DATA_DIR="\$(cd "\${VAR_APP_ROOT}/var" 2>/dev/null && pwd -P)"
fi
if [ -z "\${DATA_DIR}" ]; then
    for _dd in /vol*/@appdata/\${APPNAME}; do
        if [ -d "\${_dd}" ]; then
            DATA_DIR="\$(cd "\${_dd}" 2>/dev/null && pwd -P)" && [ -n "\${DATA_DIR}" ] && break
        fi
    done
fi
if [ -z "\${DATA_DIR}" ]; then
    DATA_DIR="\${APP_ROOT}/var"
fi
unset _dd

mkdir -p "\${DATA_DIR}" 2>/dev/null || true
GATEWAY_SOCK="\${TARGET_DIR}/hotmusic-fnos.sock"
SECONDARY_GATEWAY_SOCK="\${VAR_APP_ROOT}/hotmusic-fnos.sock"
LOG_FILE="\${DATA_DIR}/hotmusic-fnos.log"

cleanup_gateway_socks() {
    for _sk in \\
        "\${GATEWAY_SOCK}" \\
        "\${SECONDARY_GATEWAY_SOCK}" \\
        "\${APP_ROOT}/hotmusic-fnos.sock" \\
        "\${VAR_APP_ROOT}/target/hotmusic-fnos.sock" \\
        "\${APP_ROOT}/target/hotmusic-fnos.sock"; do
        if [ -n "\${_sk}" ] && { [ -S "\${_sk}" ] || [ -L "\${_sk}" ] || [ -e "\${_sk}" ]; }; then
            rm -f "\${_sk}" 2>/dev/null || true
        fi
    done
    unset _sk
}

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
After=network.target local-fs.target
RequiresMountsFor=\${TARGET_DIR} \${DATA_DIR}
StartLimitIntervalSec=0

[Service]
Type=simple
User=root
WorkingDirectory=\${DATA_DIR}
ExecStart=\${BIN_PATH} serve --data-dir \${DATA_DIR} --gateway-sock \${GATEWAY_SOCK} --gateway-sock \${SECONDARY_GATEWAY_SOCK} --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket
ExecStopPost=-\${BIN_PATH} restore --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket
StandardOutput=append:\${LOG_FILE}
StandardError=append:\${LOG_FILE}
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
        systemctl stop "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        cleanup_gateway_socks
        systemctl enable "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        if ! systemctl start "\${UNIT}" >> "\${LOG_FILE}" 2>&1; then
            hotmusic_fail "启动服务失败，请检查 \${LOG_FILE}"
        fi
        # 等待真实网关 Unix Socket 就绪并确认进程存活，彻底避免 Type=simple 异步竞态导致刚装完打开报 502 Bad Gateway
        _ready=0
        for _i in \$(seq 1 60); do
            if [ -S "\${GATEWAY_SOCK}" ] && [ ! -L "\${GATEWAY_SOCK}" ] && systemctl is-active --quiet "\${UNIT}"; then
                _ready=1
                break
            fi
            sleep 0.1 2>/dev/null || sleep 1
        done
        if [ "\${_ready}" -ne 1 ]; then
            {
                echo "=== [hotmusic-fnos] gateway socket readiness check failed (\$(date)) ==="
                echo "uname -m: \$(uname -m 2>/dev/null || echo unknown)"
                echo "BIN_PATH: \${BIN_PATH}"
                echo "GATEWAY_SOCK: \${GATEWAY_SOCK}"
                journalctl -u "\${UNIT}" -n 25 --no-pager 2>/dev/null || true
            } >> "\${LOG_FILE}" 2>&1 || true
            hotmusic_fail "服务启动异常或网关 Socket 未就绪（设备架构: \$(uname -m 2>/dev/null || echo unknown)），请检查安装包架构是否匹配或查看日志 \${LOG_FILE}"
        fi
        chmod 666 "\${GATEWAY_SOCK}" 2>/dev/null || true
        [ -S "\${SECONDARY_GATEWAY_SOCK}" ] && chmod 666 "\${SECONDARY_GATEWAY_SOCK}" 2>/dev/null || true
        exit 0
        ;;
    stop)
        systemctl stop "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        systemctl disable "\${UNIT}" >> "\${LOG_FILE}" 2>&1 || true
        if [ -n "\${BIN_PATH}" ]; then
            "\${BIN_PATH}" restore --target-sock /var/run/trim_music.socket --upstream-sock /var/run/trim_music_upstream.socket >> "\${LOG_FILE}" 2>&1 || true
        fi
        cleanup_gateway_socks
        exit 0
        ;;
    restart)
        "\$0" stop || true
        exec "\$0" start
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

# 若存在上次卸载或升级保留的配置备份，优先恢复（跳过 fnos-paths.env）
BACKUP_KEEP="/var/lib/hotmusic-fnos-keep"
if [ -d "\${BACKUP_KEEP}" ] && [ ! -f "\${DATA_DIR}/fnos-settings.json" ]; then
    for _bf in fnos-settings.json custom-sources.json custom-sources qq-credentials.json netease-credentials.json kugou-credentials.json track-registry.json playlist-extras.json daily-recommend-cache.json; do
        if [ -e "\${BACKUP_KEEP}/\${_bf}" ]; then
            cp -a "\${BACKUP_KEEP}/\${_bf}" "\${DATA_DIR}/" 2>/dev/null || true
        fi
    done
    unset _bf
fi

SETTINGS_FILE="\${DATA_DIR}/fnos-settings.json"
WIZ_QUALITY="\${wizard_default_quality:-臻品母带}"
WIZ_DIR="\${wizard_save_dir:-}"
WIZ_START="\${wizard_start_now:-true}"
WIZ_CLEAR="\${wizard_clear_after_download:-true}"

CLEAR_BOOL="true"
case "\${WIZ_CLEAR}" in
    false|False|FALSE|0|no|NO|off|OFF)
        CLEAR_BOOL="false"
        ;;
esac

json_escape() {
    printf '%s' "\$1" | tr -d '\\r\\n\\000-\\037' | sed 's/\\\\/\\\\\\\\/g; s/"/\\\\"/g'
}

# 若首次安装无配置文件，用 printf 安全输出初始 JSON（避免未加引号 heredoc 吞反斜杠或展开特殊字符）
if [ ! -f "\${SETTINGS_FILE}" ]; then
    ESC_Q="\$(json_escape "\${WIZ_QUALITY}")"
    ESC_D="\$(json_escape "\${WIZ_DIR}")"
    printf '{\\n  "saveDir": "%s",\\n  "defaultQuality": "%s",\\n  "autoDowngrade": true,\\n  "enabledPlatforms": ["kuwo"],\\n  "saveOnFavorite": true,\\n  "saveOnPlay": false,\\n  "showSourcePrefix": true,\\n  "namingTemplate": "{song} - {artist}",\\n  "artistSeparator": "、",\\n  "writeMetadata": true,\\n  "downloadLrc": false,\\n  "duplicateStrategy": "cancel",\\n  "maxConcurrent": 3,\\n  "searchLimitPerPlatform": 15,\\n  "feiniuSearchDeepPage": true,\\n  "feiniuSearchResultLimit": 60,\\n  "dailyRecommendEnabled": true,\\n  "dailyRecommendPlatform": "",\\n  "enableDownloadPlaylist": true,\\n  "saveOnAddToPlaylist": false,\\n  "clearAfterDownload": %s\\n}\\n' \\
        "\${ESC_D}" "\${ESC_Q}" "\${CLEAR_BOOL}" > "\${SETTINGS_FILE}"
fi

write_systemd_unit

# 除非用户在向导中显式关闭立即启动，否则默认一律拉起服务（避免向导布尔类型差异导致漏启动）
case "\${WIZ_START}" in
    false|False|FALSE|0|no|NO|off|OFF)
        ;;
    *)
        bash "\${SELF_DIR}/main" start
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
cleanup_gateway_socks
rm -f "\${UNIT_FILE}" 2>/dev/null || true
systemctl daemon-reload 2>/dev/null || true

# 备份用户设置与平台登录凭据至 /var/lib/hotmusic-fnos-keep（重装时自动继承，不删用户已下载歌曲）
BACKUP_KEEP="/var/lib/hotmusic-fnos-keep"
mkdir -p "\${BACKUP_KEEP}" 2>/dev/null || true
for f in fnos-settings.json custom-sources.json custom-sources qq-credentials.json netease-credentials.json kugou-credentials.json track-registry.json playlist-extras.json daily-recommend-cache.json; do
    if [ -e "\${DATA_DIR}/\${f}" ]; then
        rm -rf "\${BACKUP_KEEP}/\${f}" 2>/dev/null || true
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
for f in fnos-settings.json custom-sources.json custom-sources qq-credentials.json netease-credentials.json kugou-credentials.json tasks.json track-registry.json playlist-extras.json daily-recommend-cache.json; do
    if [ -e "\${DATA_DIR}/\${f}" ]; then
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
