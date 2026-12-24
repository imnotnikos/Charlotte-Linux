# Runs the app on the screen that $DISPLAY names, which should be an invisible one with a window manager. Commands arrive on
# stdin, and the answers are those of offscreen.py. Needs xdotool and xprop.
import json, os, re, subprocess, sys, threading, time
app = subprocess.Popen(sys.argv[1:], stdin=subprocess.DEVNULL, stdout=sys.stderr)
say = lambda o: print(json.dumps(o), flush=True)
threading.Thread(target=lambda: say({'exit': app.wait()}), daemon=True).start()
def x(*args): return subprocess.run(['xdotool', *map(str, args)], check=True, capture_output=True, text=True).stdout.split('\n')[:-1]
def prop(h, name): return subprocess.run(['xprop', '-id', h, name], capture_output=True, text=True).stdout
def named(pattern): # The windows that the window manager knows, the visible ones first.
    known = re.findall('0x[0-9a-f]+', subprocess.run(['xprop', '-root', '_NET_CLIENT_LIST'], capture_output=True, text=True).stdout)
    return sorted((h for h in known if re.search(pattern, x('getwindowname', h)[0])), key=lambda h: 'HIDDEN' in prop(h, '_NET_WM_STATE'))
main = lambda: named('Charlotte$')[0]
def place(h): return {k: int(v) for k, v in (line.split('=') for line in x('getwindowgeometry', '--shell', h))}
def at(h, px, py): p = place(h); return p['X'] + int(px), p['Y'] + int(py)
for line in sys.stdin:
    a = line.split()
    try:
        if a[0] == 'info':
            h = main(); p = place(h); state = prop(h, '_NET_WM_STATE'); w, t = map(int, x('getdisplaygeometry')[0].split())
            box = [p['X'], p['Y'], p['X'] + p['WIDTH'], p['Y'] + p['HEIGHT']]
            say({'title': x('getwindowname', h)[0], 'window': box, 'client': box, 'zoomed': 'MAXIMIZED_VERT' in state, 'iconic': 'HIDDEN' in state, 'dpi': 96, 'work': [0, 0, w, t], 'screen': [w, t]})
        elif a[0] == 'titles': say({'titles': [x('getwindowname', h)[0] for h in named('.')]})
        elif a[0] == 'last': x('key', 'Up'); time.sleep(.2); x('key', 'Return'); say({'ok': 1})
        elif a[0] == 'again': subprocess.Popen([sys.argv[1], *a[1:]], stdin=subprocess.DEVNULL, stdout=sys.stderr); say({'ok': 1})
        elif a[0] == 'move': h = main(); x('windowmove', h, a[1], a[2]); x('windowsize', h, a[3], a[4]); say({'ok': 1})
        elif a[0] == 'kill': app.kill(); say({'ok': 1})
        elif a[0] == 'restore': h = main(); x('windowmap', h); x('windowactivate', h); say({'ok': 1})
        elif a[0] == 'drag':
            h = main(); x('mousemove', *at(h, a[1], a[2])); x('mousedown', 1); time.sleep(.2); x('mousemove', *at(h, a[3], a[4])); time.sleep(.2); x('mouseup', 1); say({'ok': 1})
        elif a[0] == 'press': x('mousemove', *at(main(), a[1], a[2])); time.sleep(.1); x('click', 1); say({'ok': 1})
        elif a[0] == 'minwidth': say({'min': int(re.search(r'minimum size: (\d+)', prop(main(), 'WM_NORMAL_HINTS'))[1])})
        else: say({'error': 'not on Linux: ' + a[0]})
    except Exception as e: say({'error': repr(e)})
