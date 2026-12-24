# The desktop app

Reef.app puts the triage inbox ([inbox](inbox.md)) in your Mac's menu bar or Linux's system tray and tells you, with a banner, when something needs you: an agent asking for help, a proposal waiting on your sign-off, a landing that came back, a conflict nobody owns. It is for the person running the fleet. Agents never need it: everything it shows comes from the daemon, and `reef inbox watch` prints the same news for an agent supervising others. Its design is [ADR 0093](adr/0093-the-desktop-shell-and-raised-items.md), with [ADR 0121](adr/0121-the-desktop-shell-on-linux.md) for Linux. macOS and Linux; Windows comes later in R3.49, and [the phone](phone.md) with R3.40.

## Install

On Linux, the release carries `Reef-<version>-<target>.deb` and `Reef-<version>-<target>.rpm` for `x86_64` and `aarch64`, built on Ubuntu 22.04 for Ubuntu 22.04 and later, Debian 12 and later, and Fedora 40 and later. Download the package for your architecture, `Reef-<version>-<target>.deb.asc` for the `.deb`, `SHA256SUMS`, `SHA256SUMS.asc` and `reef-release.asc` from the release. The package is signed with the release GPG key (R3.41, [ADR 0121](adr/0121-the-desktop-shell-on-linux.md#signing)); `apt` and `dnf` do not check these signatures on a file installed by path, so check before installing. There are no apt or dnf repositories yet (R4.17).

Check the key once: `gpg --show-keys reef-release.asc` prints its fingerprint, which must be `B561 CFE8 E0F1 3A60 7C54  4DB4 C3A1 A1BB 91BD FF43`, the fingerprint of the committed `packaging/linux/reef-release.asc` (the release's `reef-release.asc` is a copy of that file).

For the `.deb`:

```sh
gpg --import reef-release.asc
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing
gpg --verify Reef-<version>-<target>.deb.asc Reef-<version>-<target>.deb
sudo apt install ./Reef-<version>-<target>.deb
```

For the `.rpm`:

```sh
sudo rpm --import reef-release.asc
rpm -K Reef-<version>-<target>.rpm    # prints "digests signatures OK"
sudo dnf install ./Reef-<version>-<target>.rpm
```

`gh attestation verify <file> --repo reef-vcs/reef` checks build provenance for the tarballs, `.mcpb`, `.dmg`, `.deb`, `.rpm`, the schema and API files and `SHA256SUMS`.

The package installs `reef`, `reef-daemon` and `reef-app` in `/usr/bin` and `Reef.desktop` in `/usr/share/applications`. A `reef` from `install.sh` in `~/.local/bin` comes first on most `PATH`s and is the one the app starts the daemon with; where `/usr/bin` comes first, the package's `reef` runs, from the same release.

## Build it

```
just shell-build    # a debug Reef.app on macOS, or the debug .deb and .rpm on Linux; prints its directory
just shell-run      # the same, opened on your daemon
```

It needs Xcode's command line tools on macOS (or the packages under [On Linux](#on-linux)), Rust's toolchain, and Node 24: `scripts/shell-build.sh` installs the Tauri CLI from `shell/package-lock.json`. `just shell-build` signs with `APPLE_SIGNING_IDENTITY`, else the first Apple Development identity in your keychain, else ad hoc. The first signing asks for your login keychain's permission ("codesign wants to sign using key"): choose **Always Allow**.

Sign with a team if you can. macOS keeps notification permission per signature: an ad-hoc app is held to its exact code, so after a rebuild macOS refuses its notifications without asking. An Apple Development or Developer ID signature stays the same across builds.

A release build (`scripts/shell-build.sh release <bin-dir>`) carries `reef` and `reef-daemon` inside the app and is signed ad hoc until Developer ID signing arrives (R4.17). macOS quarantines a downloaded `.dmg`: the first time, allow Reef in System Settings > Privacy & Security. There is no auto-update yet.

## On Linux

Install the build packages, then build and run the app on your daemon:

```sh
sudo apt-get install -y libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev
just shell-build    # the debug .deb and .rpm under target/shell/debug/bundle
just shell-run      # the debug app, with REEF_SOCKET and REEF_STATE_DIR passed through
```

- **Tray.** KDE Plasma and Ubuntu's GNOME (through its bundled AppIndicator extension) show the tray with the count and the menu. Stock GNOME (Fedora Workstation) shows no tray unless you install the "AppIndicator and KStatusNotifierItem Support" extension. Without one the app still works: banners post, a banner click or a launch from the app grid opens the window (a second launch forwards to the running app), and **Quit Reef (agents keep running)** in the launcher's right-click menu quits it.
- **Banners.** They go through the desktop's notification service (`org.freedesktop.Notifications`): posting the same item again replaces its banner, a click opens the item, and a banner for something handled elsewhere is taken back after 30 seconds. With no notification service running, the menu says **Banners are off: no notification service is running**. Linux cannot tell the app that you turned Reef's banners off in the desktop's own settings, so the menu says nothing about that.
- **Open at login.** The login item is `~/.config/autostart/Reef.desktop` and starts the app with `--login`, which shows no window. The menu shows whether it opens this copy of the app; turning the switch off removes the file and remembers the choice. A debug build is not a lasting path and offers no switch.
- **Links.** The `.deb` and `.rpm` install a desktop file with `Exec=reef-app %u` and `MimeType=x-scheme-handler/reef;`, so `reef://local/<page>` opens the app at that page; one app instance runs, and a second launch hands its arguments to it. A debug build (`just shell-run`) registers no `reef://` handler.
- **The daemon.** The app finds an installed `reef` as on macOS, plus Linuxbrew's `/home/linuxbrew/.linuxbrew/bin`; the packages' own `reef` in `/usr/bin`, beside the app, is the last resort. The daemon the app starts lives in the app's systemd scope and so ends with your session, as one started from a terminal does.
- **Files.** The app's data directory is `~/.local/share/io.github.reef-vcs.reef/`: `notices.json` keeps the banner cursor and `open-at-login` the choice.
- **Passkeys.** A sign-off, approval or passkey page offers **Continue in your browser**, which opens the launch file in your default browser with `xdg-open`. A snap-confined browser, such as Ubuntu's Firefox, cannot read the launch file in the hidden `~/.local/state/reef/ui/` directory: choose a browser installed from a `.deb`, `.rpm` or Flatpak with home access, or sign off from `reef ui` in a non-snap browser.
- **Blank window under Wayland.** Some NVIDIA drivers under Wayland leave the WebKitGTK window blank; start the app with `WEBKIT_DISABLE_DMABUF_RENDERER=1` (for example `WEBKIT_DISABLE_DMABUF_RENDERER=1 just shell-run`).

## The menu bar

The menu bar item shows how many things need you, and its menu lists the newest five, each opening its page. Below them: how many workspaces are active in how many repositories, landing pushes to a git remote that need a person, and the daemon's version. **Open Reef** opens the window; **Open at login** is described below; **Quit Reef** leaves the daemon and every agent running.

## Open at login

Reef.app adds itself as a login item by default, since a notifier that is not running notifies nothing. It is a launch agent, `~/Library/LaunchAgents/Reef.plist`, which System Settings lists under General > Login Items > Allow in the Background. To turn it off, choose **Open at login** in the menu of the copy in Applications: the app removes the launch agent and remembers the choice, and does not add it again until you choose it again. The switch in System Settings stops the launch agent without removing it, and the menu does not show that switch.

While the choice is on, a launch points the launch agent at the app's current path, so after you move Reef.app, opening it once keeps open at login working. A copy that will not be at its path at the next login adds nothing and its menu reads **Open at login: move Reef to Applications**: one run from the mounted `.dmg`, one macOS runs from a temporary copy because it is quarantined (move it to Applications first), and a debug build (`just shell-run`). The checkmark shows only when the launch agent opens this copy of the app.

## Banners

A banner shows the daemon's sentence for the item ("Asks for help", "Needs a sign-off from release") and the repository's name, never an agent's own words. Clicking it opens the item.

- Each item is announced once. The daemon numbers each needs-you-now episode ([what is news](inbox.md#what-is-news)), and the app keeps how far it has read in `~/Library/Application Support/io.github.reef-vcs.reef/notices.json`, so restarting the app or the daemon announces nothing twice, and what arrived while the app was closed is announced when it starts.
- What already needed you when the app first saw a repository is not announced; the menu bar count shows it.
- More than three at once make one banner ("5 things need you").
- A proposal rewritten while it waits for your sign-off is announced again (the sign-off binds its tree), and so is a new ask on the same proposal, such as a landing that came back after your sign-off. A landing that comes back a second time on the same commit is not announced again.
- After the daemon restarts, nothing is announced again.
- A banner for something handled elsewhere (answered, signed off, landed) is taken out of Notification Center 30 seconds after it leaves.
- With notifications off for Reef, the menu says so and opens System Settings.

## The window

The window is the daemon's own web UI, opened on a session the app asks the daemon for. No token is printed or put on a command line. It shows only the daemon's own pages; any other link opens in your browser, and the page cannot call into the app. Closing the window frees its memory; the menu bar item stays.

A passkey ceremony (signing off, approving, adding a passkey) cannot run inside the app: macOS runs passkeys in an app's web view only for the app's own web domains. Those pages offer **Continue in your browser**, which opens the same page in your default browser on a session of its own, against the same daemon address the daemon checks. The window updates when the sign-off lands.

## Links

`reef://local/<page>` opens the window at a page of the web UI: `reef://local/` for the inbox, `reef://local/repos/<repo>/proposals/<change>` for a proposal, `reef://local/repos/<repo>/items/<key>` for an inbox item by its key. A link carries only a page of the daemon's own address: no host, query or token, and opening a page never acts by itself.

## How it finds the daemon

The app uses the daemon on your socket, whoever started it, when it serves API revision 46 or later. When none answers at launch, it starts one with `reef daemon start`, from an installed `reef` (Homebrew, `install.sh`, `cargo install`) first and its own otherwise, so it never moves your database ahead of the CLI you installed. The daemon runs on its own and outlives the app. A daemon that stops while the app runs is not started again by the app: the menu offers **Start the daemon**. A daemon older than the app needs is restarted from the menu only when no workspace is active.

The app reads `REEF_SOCKET`, `REEF_STATE_DIR` and `REEF_CONFIG` as the CLI does, but an app opened from the Finder or at login gets no shell environment, so it uses the default daemon. `just shell-run` passes yours.

## Cost

With the window closed, the app holds one `WatchInbox` stream and reads the daemon's status at each 15-second keepalive; it has no timer of its own. Measured on an M-series Mac (2026-11-22): a release build idle with no window has a 14 MB physical footprint (`vmmap`; `ps` reports about 76 MB of resident pages, most of them system frameworks shared with other apps) and used no measurable CPU over two minutes; a debug build used 0.08 s of CPU over ten minutes. The app is about 8 MB, plus `reef` and `reef-daemon` in a release build. Opening the window adds the web page's own streams and WebKit's processes, which closing it frees. The daemon serves the app's stream from the board every stream shares.

## Limits

- macOS 13 or later; Linux packages are built on Ubuntu 22.04, for Ubuntu 22.04 and later, Debian 12 and later, and Fedora 40 and later.
- Linux: GNOME needs the AppIndicator extension for the tray.
- Windows: not yet (R3.49).
- No auto-update, and ad-hoc release builds, until R4.17.
- Banners from a build signed ad hoc stop after a rebuild or an update (see Build it).
- The app watches every registered repository; there is no per-repository mute. The system's Focus modes silence it.
