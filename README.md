# <img src="docs/icon.png" width="40" alt=""> Charlotte for Linux

A small web browser written in Rust, named after the spider in *Charlotte's Web*. This is the **test version for Linux**.
The Windows version is at [imnotnikos/Charlotte](https://github.com/imnotnikos/Charlotte).

> **For testing only.** It works in automatic tests on Ubuntu 22.04 and 24.04, but nobody has tried it on a real screen, a
> real graphics card, Linux Mint or Wayland yet. It has had no independent security review, isn't signed, and **doesn't update
> itself**, so security fixes only come with a new download. Use your normal browser for banking and other important accounts.

## Install it

For 64-bit Intel and AMD computers with **Ubuntu 22.04 or newer** or **Linux Mint 21 or newer**. It needs about 300 MB.

1. Download `charlotte_0.1.1_amd64.deb` from the [releases](../../releases).
2. Compare its checksum with the one in the release notes: `sha256sum charlotte_0.1.1_amd64.deb`
3. Install it, from the folder it's in:

```sh
sudo apt install ./charlotte_0.1.1_amd64.deb
```

Then start **Charlotte** from the menu, or run `charlotte`. To remove it, run `sudo apt remove charlotte`. What you saved stays in
`~/.local/share/charlotte` until you delete that folder.

## Known problems

- **Many videos don't play:** anything that needs H.264 or AAC. YouTube uses other formats.
- Protected videos and music (Netflix, Spotify) don't play.
- "Print" makes a PDF and opens it in your PDF viewer, which prints.
- The window can't be resized by its top edge.

[docs/LINUX.md](docs/LINUX.md) has the full list, how it was tested, and how much memory it uses next to Chrome and Firefox.

## Report a problem

Open an [issue](../../issues) with your system and its version, X11 or Wayland (`echo $XDG_SESSION_TYPE`), your graphics card, what you
did, and what happened. Leave out private addresses, names and passwords.

## Features

- **Tabs** in the title bar, with a > button for more pages when they don't fit. The memory saver keeps three
  background tabs loaded, preferring the ones you keep coming back to, plus any that play sound, download something or
  hold a form you filled in or sent. The others load again when you open them.
- **Address bar** that opens addresses, searches DuckDuckGo for everything else, and suggests searches as you type.
  It completes to the sites you visit most. Remove one with its X or Shift+Delete.
  Start with `?` to always search.
- **Bookmarks** in folders, with a star button, a bookmarks bar, a manager, and import and export of the HTML bookmark
  files that Chrome, Edge and Firefox use.
- **Passwords and autofill**, encrypted with a master password. Import them from Edge, Chrome or Firefox, and click a
  sign-in or address box to fill it in.
- **History and Settings** screens with search.
- **Default browser:** choose it in Settings under System and performance. Links from other programs open as tabs.
- **Split view:** two pages side by side, with a divider you can drag.
- **Always in Focus:** pick sites that shouldn't notice when you switch away. They keep running at full speed.
- **Wiki Mode (F9)** turns a page into plain text, images and working buttons, with a contents box. Pick a look, hide
  images, load pages without scripts, or keep it off on some sites: right-click its button in the address bar.
- **Home Tab** with your favorite sites as tiles. Add a site by pasting its address, and Charlotte
  reads its icon, main color, title and description. Drag tiles to sort them, and pick your own wallpaper.
- **Ad and tracker blocking** with EasyList, EasyPrivacy and uBlock Origin's lists, updated daily. The shield in the
  address bar shows how much was blocked, and turns blocking off for a site that needs it.
- **Protection:** warnings for dangerous sites from three public lists, a sandbox for every site, blocked popups, and a "Not secure"
  label that stays even if you click past a certificate warning.

## Shortcuts

| Keys | Action |
|---|---|
| Ctrl+T / Ctrl+W | New tab / close tab |
| Ctrl+Shift+T | Reopen the closed tab |
| Ctrl+Shift+K | Duplicate the tab |
| Ctrl+Shift+W | Close the window |
| Ctrl+Tab / Ctrl+Shift+Tab, or Ctrl+Page Down / Page Up | Next / previous tab |
| Ctrl+1 to Ctrl+8, Ctrl+9 | Pick a tab, last tab |
| Ctrl+L, Alt+D or F6 | Address bar |
| Alt+Left / Alt+Right / Alt+Home | Back / forward / Home |
| Ctrl+D | Bookmark this page |
| Ctrl+Shift+B | Show or hide the bookmarks bar |
| Ctrl+Shift+O | Bookmark manager |
| Ctrl+R or F5 | Reload |
| Ctrl+F | Find in page |
| Ctrl+N | New window |
| Ctrl+H | History |
| Ctrl+J / Ctrl+P | Downloads / print |
| Shift+Esc | Browser task manager |
| F12 or Ctrl+Shift+I | Inspect the page |
| F9 | Wiki Mode |
| F11 | Full screen |

Ctrl+click or middle-click a link or tile to open it in a tab behind the page. It loads when you go to it.

## Build it

You need a current Rust from [rustup](https://rustup.rs), and Python 3 for the package. The first build downloads the engine.

```sh
sudo apt install build-essential
cargo build --release --locked
sh package.sh
```

That makes `dist/charlotte_0.1.1_amd64.deb`. The same code also builds the Windows version.

## Documentation

- [Linux](docs/LINUX.md): differences, sandbox, tests and measurements
- [Security and privacy](docs/SECURITY.md): protections, known gaps, and network use
- [Architecture](docs/ARCHITECTURE.md) and [plan](docs/PLAN.md), written for the Windows version
- [Changelog](CHANGELOG.md)

## License

[MIT](LICENSE). The engine is the [Chromium Embedded Framework](https://bitbucket.org/chromiumembedded/cef) (BSD). Ad blocking uses
Brave's [adblock](https://github.com/brave/adblock-rust) library (MPL-2.0). The package puts the licenses of the engine and of all
libraries in `/usr/share/doc/charlotte`. The filter lists are downloaded from their makers and have their own licenses. The starter
tile logos come from [Simple Icons](https://simpleicons.org) (CC0) and are trademarks of their owners.
