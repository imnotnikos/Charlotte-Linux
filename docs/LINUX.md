# Charlotte on Linux

**State:** the whole browser runs, from the same code as on Windows. The same tests check both, on Ubuntu 24.04 for Linux. The
package installs, starts and uninstalls on Ubuntu 22.04 and 24.04. It's made for Linux Mint 21 and newer too. **Not tried yet:**
Mint, Wayland, a real screen and a real graphics card.

## Install

```sh
sudo apt install ./charlotte_0.1.0_amd64.deb
```

That puts everything in `/usr/lib/charlotte`, adds Charlotte to the menu, and lets it start its sandbox. `sudo apt remove charlotte`
removes it. What you saved stays in `~/.local/share/charlotte`.

**The engine doesn't update itself**, unlike on Windows. Every security fix of Chromium needs a new package of Charlotte.

## What differs from Windows

- Videos in H.264 and sound in AAC don't play, because CEF's ready-made builds leave them out. YouTube uses other formats, but
  many other sites don't. Protected videos (Netflix, Spotify) don't play either: there's no Widevine.
- Only Charlotte's own lists warn of dangerous sites. There's no SmartScreen.
- "Print" makes a PDF and opens it in the system's viewer, which prints.
- Deleting cookies and the cache always deletes all of them, whatever time you choose. What sites keep besides cookies is only
  deleted for the sites that are open.
- The speaker icon misses sound without a player in the page (Web Audio) and in frames of other sites.
- Requests of service workers aren't checked for ads.
- An update waits for a click on its button. Charlotte can't tell when you are away.
- The window can't be resized by its top edge.
- On the first page of a new tab, the scripts that undo ads and tracking can start after the page's own. Blocked files and boxes
  aren't affected, and the next pages are fine.

## Engine

**CEF**, which is Chromium for embedding, through the `cef` crate. The first prototype used WebKitGTK.

| | WebKitGTK | CEF |
|---|---|---|
| Same behavior as on Windows | No | Close, WebView2 is Chromium too |
| Existing code for autofill and Wiki Mode | New | Speaks the same DevTools protocol |
| Checking each request | Filters inside the engine | Yes, a handler for each request |
| Menus over the page, dragging by the tab bar | Own code | Overlay views and draggable regions |
| Unloading a tab without losing its history | Yes | No, Charlotte has to keep the addresses itself |
| Knowing which tab plays sound | Yes | Nothing found, needs another way |
| Security updates | From Ubuntu and Mint | **Charlotte must release them** |
| Size | Already installed | About 300 MB installed: the engine alone is 272 MB |

Ruled out: Qt WebEngine, because a fix for it on Ubuntu 24.04 needed Ubuntu Pro (USN-8347-1), and Servo, because nothing
found shows that it is ready for everyday sites.

## Sandbox

Every page process runs in Chromium's sandbox, and every site gets a process of its own (`site-per-process`). Charlotte ignores
Chromium's command line options, so nothing can turn that off from outside. Without a working sandbox, the engine ends itself.

Ubuntu 24.04 and newer, and Mint 22, only let programs with an AppArmor profile start one. The package has to install a profile
such as this one, which works on Ubuntu 24.04:

```
abi <abi/4.0>,
include <tunables/global>
profile charlotte /usr/lib/charlotte/charlotte flags=(unconfined) {
  userns,
}
```

The package does that. For a build of your own, put the full path of `target/release/charlotte` in place of the one above, save
it as `/etc/apparmor.d/charlotte`, and load it with `sudo apparmor_parser -r /etc/apparmor.d/charlotte`. Don't turn the sandbox
off instead: it would also change the measurements.

A crash writes no copy of the memory to the disk, because pages and passwords would be in it.

## Build and test

Needs a current Rust from rustup, and Node 22 for the tests. The first build downloads CEF.

```sh
sudo apt install build-essential xvfb dbus xdotool openbox x11-utils
cargo build --release
sh package.sh
node tests/live.mjs
sh tests/linux-input.sh
sh tests/compare.sh sites
dbus-run-session -- xvfb-run -a -s "-screen 0 1280x900x24" node tests/many.mjs
```

`package.sh` makes the package, `live.mjs` tests everything over the developer tools, `linux-input.sh` uses a real mouse and keyboard
and checks the sandbox, and the last two measure. `private` is the number to compare with the private working set in
[PLAN.md](PLAN.md). Goals: under 1 GB at most with 36 tabs, and every click answered within 50 ms.

## Measured

On 2026-12-23, on GitHub's machines with Ubuntu 24.04, CEF 158 and **no graphics card**, so the processor drew everything.
Private memory in MB.

**After starting with the four sites of [PLAN.md](PLAN.md)**, 25 seconds later, with `tests/compare.sh`:

| | Empty | Four sites, six runs |
|---|---|---|
| Charlotte | 262 | 480 to 498 |
| Chrome | 278 to 290 | 646 to 754 |
| Firefox | 482 to 668 | 872 to 1,285 |

This is not the same work: Charlotte loads the first site, and the other three when you go to them. Chrome and Firefox load all
four. For the page of YouTube alone, Charlotte took 215 to 228 and Chrome 223, so one page takes about the same.

**36 tabs**, going to a new one each second, with `tests/many.mjs`, 15 runs: 818 to 1,052 MB at most, once over the goal of 1 GB,
and 598 to 697 MB 15 seconds after the last tab, with 5 or 6 pages loaded. The goal for a click on a tab is 50 ms. Depending on the
machine, the middle one took 12 to 85 ms and nine of ten took up to 24 to 160 ms, so that goal is **not always met**. The time is
until the toolbar shows the choice, not until the page is there.

**The allocator** makes the difference. Chrome has one of its own, but CEF uses the system's, which keeps what pages no longer need.
`save_memory` in `src/linux/native.rs` limits that. With and without it on the same four machines, 36 tabs took 824 to 1,052 and
1,321 to 1,585 MB at most. Clicks took about one and a half times as long with it.

A click right after a page opens can get lost, because Chromium ignores clicks until the page is drawn. Without a graphics card,
that took up to three seconds after the very first start, and 50 ms for later pages.

## Next

1. Try it on a real computer: Ubuntu, Mint, Wayland, a graphics card, more than one screen, and screens with scaling.
2. A way to release engine updates quickly, and to tell people about them.
3. Filter lists for the requests of service workers.
4. H.264 and AAC, which need an engine built by ourselves.
5. The gaps under "What differs from Windows".
