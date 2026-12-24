#!/bin/sh
# Uses Charlotte on Linux with a real mouse and keyboard, on an invisible screen with a window manager, and checks its
# sandbox and ad blocking. Build it first, with cargo build --release, or name another program in $CHARLOTTE. Needs xdotool, openbox, python3, and a.example and b.example in
# /etc/hosts as 127.0.0.1.
set -eu
cd "$(dirname "$0")/.."
if [ "${1:-}" != inside ]; then
    exec dbus-run-session -- xvfb-run -a -s "-screen 0 1600x1000x24" sh "$0" inside
fi
# Fresh lists of our own, so nothing is downloaded.
work=$(mktemp -d)
export XDG_DATA_HOME="$work/data" XDG_CONFIG_HOME="$work/config" # The second one is where the default browser is kept.
filters=$XDG_DATA_HOME/charlotte/filters
mkdir -p "$filters" "$work/site" "$XDG_CONFIG_HOME"
for list in easylist easyprivacy ublock-privacy ublock-unbreak ublock-quick-fixes phishing malware ublock-badware; do
    echo '! empty' > "$filters/$list.txt"
done
cat > "$filters/ublock-ads.txt" <<'END'
/ads.js$script
/stub.js$script,redirect=noop.js
##.ad-banner
a.example##+js(set, early, true)
b.example##+js(set, early, true)
END
cat > "$work/site/index.html" <<'END'
<!doctype html>
<script>
  const all = [], tell = name => { all.push(name); document.title = all.sort().join(' '); };
  tell(window.early === true ? 'early' : 'late');
  onmessage = e => tell(e.data);
</script>
<script src="ads.js" onload="tell('ad')" onerror="tell('blocked')"></script>
<script src="stub.js" onload="tell(window.stub ? 'ad' : 'stand-in')" onerror="tell('nothing')"></script>
<p class="ad-banner" id="banner">Buy this</p>
<script>
  const timer = setInterval(() => { if (getComputedStyle(banner).display === 'none') { clearInterval(timer); tell('hidden'); } }, 50);
</script>
<iframe src="http://b.example:8123/frame.html"></iframe>
END
echo '<!doctype html><script>parent.postMessage(window.early === true ? "frame" : "late-frame", "*")</script>' > "$work/site/frame.html"
echo 'window.stub = 1' | tee "$work/site/ads.js" > "$work/site/stub.js"
python3 -m http.server 8123 --bind 127.0.0.1 --directory "$work/site" 2>"$work/requests.txt" & server=$!
trap 'kill $server; rm -rf "$work"' EXIT

peek() { # What the browser's own pages think, for when something fails.
    node -e '
      const all = (await (await fetch("http://127.0.0.1:9333/json/list")).json()).filter(t => t.title === "Toolbar");
      for (const t of all) {
        const ws = new WebSocket(t.webSocketDebuggerUrl); await new Promise(r => ws.onopen = r);
        ws.send(JSON.stringify({ id: 1, method: "Runtime.evaluate", params: { returnByValue: true, expression: "[document.title, document.hasFocus(), document.activeElement?.id, document.activeElement?.value, document.visibilityState, typeof state === \"undefined\" ? \"\" : state.url + \"~\" + JSON.stringify(state.tabs).slice(0, 400), String(window.M ??= (old => { ipc.postMessage = m => { M.push(m); old(m); }; return []; })(ipc.postMessage)), String(window.K ??= (addEventListener(\"keydown\", e => K.push(e.key), true), addEventListener(\"keypress\", e => K.push(\"press \" + e.key), true), [])), innerWidth + \"x\" + innerHeight].join(\" | \")" } }));
        console.log("PEEK", await new Promise(r => ws.onmessage = e => r(JSON.parse(e.data).result?.result?.value))); ws.close();
      }' --input-type=module || true
}
fail() { peek; echo "FAILED: $1"; xdotool getwindowname "$window" || true; cat "$work/requests.txt"; exit 1; }
title() { # Waits for a window title.
    for _ in $(seq 60); do
        [ "$(xdotool getwindowname "$window")" = "$1 - Charlotte" ] && return
        sleep 0.25
    done
    fail "the title isn't $1"
}
place() { eval "$(xdotool getwindowgeometry --shell "$window")"; } # Sets X, Y and WIDTH.
click() { place; xdotool mousemove $((X + $1)) $((Y + $2)) sleep 0.2 click 1 sleep 0.3; }

openbox >/dev/null 2>&1 & sleep 1
CHARLOTTE_DEBUG_PORT=9333 "${CHARLOTTE:-target/release/charlotte}" & charlotte=$!
for _ in $(seq 60); do # Fails while windows are still changing.
    window=$(xdotool search --onlyvisible --name ' - Charlotte$' 2>/dev/null | head -1) && [ -n "$window" ] && break
    sleep 0.25
done
[ -n "$window" ] || { echo "FAILED: no window"; exit 1; }
title "New tab"
sleep 5 # Chromium ignores clicks until a page is drawn, which takes long after the first start of a computer.
echo "ok: starts"

peek
click 500 60
peek
xdotool type --delay 30 example.com
sleep 0.5; peek
xdotool key Return
title "Example Domain"
echo "ok: typing an address and Enter"

click $((WIDTH - 110)) 15
sleep 1
xprop -id "$window" WM_STATE | grep -q Iconic || fail "the button doesn't minimize"
xdotool windowmap "$window" windowactivate "$window"
sleep 1.5
xdotool key ctrl+l
sleep 0.3
xdotool type --delay 30 http://a.example:8123/
xdotool key Return
title "blocked early frame hidden stand-in"
if grep -q '\.js' "$work/requests.txt"; then fail "a blocked file was asked for"; fi
echo "ok: minimizing, and the keyboard right after coming back"
echo "ok: blocks requests and boxes, and runs scripts before the page's own"

place; before=$X,$Y
xdotool mousemove $((X + 800)) $((Y + 15)) mousedown 1 sleep 0.3 mousemove_relative 60 50 sleep 0.3 mousemove_relative 60 50 sleep 0.3 mouseup 1
sleep 1; place
[ "$before" != "$X,$Y" ] || fail "the tab bar doesn't move the window"
echo "ok: the tab bar moves the window, from $before to $X,$Y"

# The toolbar, the Home Tab and the site. Sandboxed ones have process numbers of their own and a system call filter.
sandboxed=0
for page in $(pgrep -f 'release/charlotte|lib/charlotte/charlotte'); do
    if grep -q '^Seccomp:.2' "/proc/$page/status" && [ "$(awk '/^NSpid/ {print NF}' "/proc/$page/status")" -ge 4 ]; then
        sandboxed=$((sandboxed + 1))
    fi
done
[ "$sandboxed" -ge 3 ] || fail "only $sandboxed processes have a sandbox"
echo "ok: $sandboxed processes in the sandbox"

tools() { # tools <keys>: opens the developer tools and closes them like a user.
    xdotool key "$1"
    for _ in $(seq 40); do box=$(xdotool search --onlyvisible --name DevTools 2>/dev/null | head -1) && [ -n "$box" ] && break; sleep 0.25; done
    [ -n "$box" ] || fail "$1 doesn't open the developer tools $2"
    echo "ok: $1 opens the developer tools $2, $(xdotool getwindowgeometry "$box" | tail -1)"
    [ "${3:-}" = stay ] && return
    sleep 1.5; xdotool windowactivate --sync "$box" key alt+F4
    for _ in $(seq 40); do xdotool search --onlyvisible --name DevTools >/dev/null 2>&1 || break; sleep 0.25; done
    if xdotool search --onlyvisible --name DevTools >/dev/null 2>&1; then fail "the developer tools don't close"; fi
    xdotool windowactivate --sync "$window"; sleep 0.5
}
tools F12 "after dragging the window"
click 600 500
tools ctrl+shift+i "from the page"

if [ -n "${CHARLOTTE:-}" ]; then # Only an installed one can be the default browser.
    mkdir -p "$XDG_DATA_HOME/applications" # Another one is the default at first.
    printf '[Desktop Entry]\nType=Application\nName=Other\nExec=/bin/true %%u\n' > "$XDG_DATA_HOME/applications/other.desktop"
    printf '[Default Applications]\n%s=other.desktop\n' text/html > "$XDG_CONFIG_HOME/mimeapps.list"
    printf '%s=other.desktop\n' x-scheme-handler/http x-scheme-handler/https >> "$XDG_CONFIG_HOME/mimeapps.list"
    xdotool key ctrl+l sleep 0.3 type --delay 30 charlotte://settings/system
    xdotool key Return
    node -e '
      const run = async (t, expression) => {
        const ws = new WebSocket(t.webSocketDebuggerUrl); await new Promise(r => ws.onopen = r);
        ws.send(JSON.stringify({ id: 1, method: "Runtime.evaluate", params: { returnByValue: true, expression } }));
        const said = await new Promise(r => ws.onmessage = e => r(JSON.parse(e.data).result?.result?.value)); ws.close(); return said;
      };
      const wait = async what => {
        for (let i = 0; i < 60; i++) {
          for (const t of (await (await fetch("http://127.0.0.1:9333/json/list")).json()).filter(t => t.webSocketDebuggerUrl))
            if (await run(t, what)) return;
          await new Promise(r => setTimeout(r, 250));
        }
        console.log("FAILED: " + what); process.exit(1);
      };
      await wait(`(b => b && !b.hidden && (b.click(), true))(document.getElementById("makeDefault"))`);
      await wait(`document.getElementById("isDefault")?.textContent.includes("open in Charlotte")`);
    ' --input-type=module || fail "it can't become the default browser"
    [ "$(xdg-settings get default-web-browser)" = charlotte.desktop ] || fail "it isn't the default browser"
    xdg-open http://a.example:8123/
    # shortcut: "early" or "late" both count, because our scripts can miss the first page of a new tab. See docs/LINUX.md.
    for _ in $(seq 60); do xdotool getwindowname "$window" | grep -q '^blocked .*stand-in - Charlotte$' && break; sleep 0.25; done
    xdotool getwindowname "$window" | grep -q '^blocked .*stand-in - Charlotte$' || fail "a link from another program doesn't open"
    [ "$(xdotool search --onlyvisible --name ' - Charlotte$' | wc -l)" = 1 ] || fail "a link opens another window"
    echo "ok: becomes the default browser, and opens a link from another program as a tab"
fi
click 600 500
tools F12 "a third time" stay
xdotool windowactivate "$window" windowraise "$window" sleep 0.5 # They stay open, so closing has to cope with them.

click $((WIDTH - 20)) 15
for _ in $(seq 40); do kill -0 "$charlotte" 2>/dev/null || break; sleep 0.25; done
if kill -0 "$charlotte" 2>/dev/null; then fail "the close button doesn't end it"; fi
wait "$charlotte" || fail "it ended with an error"
echo "ok: the close button ends it"
