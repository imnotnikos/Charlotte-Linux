"""Memory of whole browsers on Linux, all measured in the same way. Usage: memory.py <name> <command...>
With --now <pid>, it only prints the private MB of a browser that is running."""
import collections, os, pathlib, signal, subprocess, sys, tempfile, time

WAIT = 25  # Seconds, until the pages have loaded.


def tree(root):
    children = collections.defaultdict(list)
    for stat in pathlib.Path('/proc').glob('[0-9]*/stat'):
        try:
            children[int(stat.read_text().rsplit(')', 1)[1].split()[1])].append(int(stat.parent.name))
        except (OSError, IndexError):
            pass  # It just ended.
    found = [root]
    for pid in found:
        found += children[pid]
    return found


def private(pid):
    path = f'/proc/{pid}/smaps_rollup'
    try:
        text = pathlib.Path(path).read_text()
    except PermissionError:  # Chromium's sandbox hides its processes from other programs of the same user.
        text = subprocess.run(['sudo', '-n', 'cat', path], capture_output=True, text=True, check=True).stdout
    lines = text.splitlines()
    return sum(int(line.split()[1]) for line in lines if line.startswith(('Private_Clean:', 'Private_Dirty:')))


if sys.argv[1] == '--now':
    total = 0
    for pid in tree(int(sys.argv[2])):
        try:
            total += private(pid)
        except (OSError, subprocess.CalledProcessError):
            pass  # It just ended.
    sys.exit(print(total // 1024))
name, command = sys.argv[1], sys.argv[2:]
with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as profile:
    command = [part.replace('PROFILE', profile) for part in command]
    browser = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(WAIT)
    if browser.poll() is not None:
        sys.exit(f'{name} ended by itself with {browser.returncode}')
    sizes, unreadable = collections.defaultdict(list), 0
    for pid in tree(browser.pid):
        try:
            # Chromium's processes all have the same name, but say what they do.
            kind = pathlib.Path(f'/proc/{pid}/cmdline').read_text().replace('\0', ' ').partition(' --type=')[2].split(' ')[0]
            sizes[f"{pathlib.Path(f'/proc/{pid}/comm').read_text().strip()} {kind}".strip()].append(private(pid))
        except (OSError, subprocess.CalledProcessError):
            unreadable += 1
    total = sum(map(sum, sizes.values()))
    print(f'RESULT {name}: {total // 1024} MB private, {sum(map(len, sizes.values()))} processes, {unreadable} unreadable')
    for kind, parts in sorted(sizes.items(), key=lambda item: -sum(item[1])):
        print(f'RESULT     {kind}: {[part // 1024 for part in sorted(parts, reverse=True)]} MB')
    os.killpg(browser.pid, signal.SIGKILL)
    time.sleep(1)
