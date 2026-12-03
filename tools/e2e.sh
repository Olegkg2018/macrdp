#!/usr/bin/env bash
# Наскрізна перевірка на Linux: сервер macrdp з синтетичним екраном + справжній RDP-клієнт IronRDP (tools/probe).
# Перевіряє: вхід з правильним паролем (NLA) дає непорожній знімок; неправильний пароль відхилено;
# після 5 невдалих спроб навіть правильний пароль блокується.
set -u
cd "$(dirname "$0")/.."
export MACRDP_DIR=$(mktemp -d) PORT=${PORT:-23389}
PASS='correct-horse-battery'
pass=0; fail=0
ok() { echo "  ✓ $1"; pass=$((pass+1)); }
bad() { echo "  ✗ $1"; fail=$((fail+1)); }
trap 'kill $SRV 2>/dev/null; rm -rf "$MACRDP_DIR"' EXIT

cargo build -q || exit 2
echo "$PASS" | target/debug/macrdp init --user tester --password-stdin --port "$PORT" >/dev/null || exit 2
MACRDP_SYNTHETIC_FRAMES=12 target/debug/macrdp run --synthetic >"$MACRDP_DIR/server.log" 2>&1 & SRV=$!
for i in $(seq 1 50); do (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null && break; sleep 0.2; done

PROBE=tools/probe/target/debug/probe
# маленьке вікно за замовчуванням: у debug-збірці великі бітмапи кодуються секундами, і клієнт не дочікується кадру
shot() { PROBE_SIZE=${PROBE_SIZE:-1024x640} timeout 40 $PROBE --host 127.0.0.1 --port "$PORT" -u tester -p "$1" -o "$2" >"$MACRDP_DIR/probe.log" 2>&1; }

echo "== мережа"
if ss -ltn 2>/dev/null | grep -E ":$PORT\b" | grep -qv "127.0.0.1:$PORT"; then bad "порт слухає не лише loopback"; else ok "слухає лише 127.0.0.1:$PORT"; fi

echo "== вхід"
if shot "$PASS" "$MACRDP_DIR/ok.png" && [ -s "$MACRDP_DIR/ok.png" ]; then ok "правильний пароль: знімок отримано ($(stat -c%s "$MACRDP_DIR/ok.png") байт)"; else bad "правильний пароль не працює"; tail -5 "$MACRDP_DIR/probe.log"; fi
png_size() { python3 -c 'import struct,sys;print("%dx%d"%struct.unpack(">II",open(sys.argv[1],"rb").read()[16:24]))' "$1"; }
for sz in 1920x1080 1366x768; do
  if PROBE_SIZE=$sz shot "$PASS" "$MACRDP_DIR/s.png" && [ "$(png_size "$MACRDP_DIR/s.png")" = "$sz" ] && grep -q "розмір кадру ${sz/x/×}" "$MACRDP_DIR/server.log"; then ok "вікно $sz: робочий стіл і кадр того самого розміру"; else bad "вікно $sz: розмір не збігається ($(png_size "$MACRDP_DIR/s.png" 2>/dev/null))"; fi
done
python3 - "$MACRDP_DIR/ok.png" <<'PY' && ok "знімок не порожній (є різні кольори, смуга й градієнт)" || bad "знімок порожній"
import sys,zlib,struct
d=open(sys.argv[1],'rb').read()
assert d[:8]==b'\x89PNG\r\n\x1a\n'
w,h=struct.unpack('>II',d[16:24])
i=8;idat=b''
while i<len(d):
    n,=struct.unpack('>I',d[i:i+4]);t=d[i+4:i+8]
    if t==b'IDAT': idat+=d[i+8:i+8+n]
    i+=12+n
raw=zlib.decompress(idat)
colors=set(raw[k:k+3] for k in range(0,min(len(raw),200000),7))
print('   розмір',w,'x',h,'унікальних зразків кольору:',len(colors))
sys.exit(0 if (w,h)==(1024,640) and len(colors)>50 else 1)
PY

echo "== обриви клієнта не блокують"
for i in $(seq 1 8); do (exec 3<>/dev/tcp/127.0.0.1/$PORT; sleep 0.2; exec 3>&-) 2>/dev/null; done
sleep 0.5
if shot "$PASS" "$MACRDP_DIR/after_aborts.png" && [ -s "$MACRDP_DIR/after_aborts.png" ]; then ok "після 8 обривів з'єднання правильний пароль усе ще пускає"; else bad "обриви клієнта заблокували адресу"; fi

echo "== захист"
rm -f "$MACRDP_DIR/bad.png"
if shot 'wrong-password-123' "$MACRDP_DIR/bad.png"; then bad "неправильний пароль прийнято!"; else ok "неправильний пароль відхилено"; fi
[ -s "$MACRDP_DIR/bad.png" ] && bad "при поганому паролі отримано знімок" || ok "знімка без автентифікації немає"
for i in 1 2 3 4 5; do shot 'wrong-password-123' "$MACRDP_DIR/bad.png" >/dev/null 2>&1; done
if shot "$PASS" "$MACRDP_DIR/after.png"; then bad "після 5 невдач правильний пароль усе ще пускає (немає блокування)"; else ok "після 5 невдач IP заблоковано"; fi
grep -q "$PASS" "$MACRDP_DIR/server.log" && bad "пароль потрапив у журнал сервера" || ok "пароль не потрапив у журнал сервера"
grep -qi "wrong-password" "$MACRDP_DIR/server.log" && bad "хибний пароль потрапив у журнал" || ok "хибні паролі не логуються"

echo "підсумок: $pass ✓, $fail ✗"
[ "$fail" -eq 0 ]
