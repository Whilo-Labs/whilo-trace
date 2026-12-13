Whilo Trace watches the network path to several hosts at once: per-hop loss and latency in real time, a timeline from 5 minutes to 24 hours, local history and a report for your ISP.

## What's new in 0.4.1

A small release about what the app sends over the network by itself, and who makes it.

- **One question before the app goes online by itself.** The check for a newer places database of the route map now waits for your yes, as the check for new versions does. The status bar asks once about both: "Tell you about new versions and check for a new places database?" If you answered about new versions before, it asks about the places database alone. Each can be turned on or off later in the settings. If you update from 0.4.0 and never changed the places database setting, the check stays off until you answer.
- **About.** The settings end with an About block: the version, Whilo Labs, the license, and links to the project page, the license and the code signing policy.
- **Privacy.** The README has a [Privacy](https://github.com/Whilo-Labs/whilo-trace#privacy) section: what the app sends over the network and when. There is no account, no telemetry and no analytics, and nothing is sent to the authors.
- **Code signing policy.** The README has a [Code signing policy](https://github.com/Whilo-Labs/whilo-trace#code-signing-policy): once the SignPath Foundation accepts the project, the Windows files will be signed with its certificate. This release is not signed yet.

0.4.0 added the tray, the start with the system, alerts, hop places and networks, route changes, the comparison with a day or a week before, and a week and a month of history; see its [release notes](https://github.com/Whilo-Labs/whilo-trace/releases/tag/v0.4.0).

**Updating from 0.3.x:** the first start adds an index to the history file (this came in 0.4.0), so a large history may take a few seconds longer to open once.

**Updating from 0.2.x:** five minutes after the first start, history older than 30 days is deleted (this came in 0.3.0). To keep it, open the settings right after the start and choose "always" under History.

## Downloads

| System | File | Notes |
|---|---|---|
| Windows 10 and 11 (x64) | `whilo-trace-*-windows-x64-setup.exe` | Installer for the current user, no administrator rights needed |
| | `whilo-trace-*-windows-x64-portable.zip` | No installation: unpack and run `whilo-trace.exe`; the command line tool is inside too |
| Linux (x86_64) | `whilo-trace-*-linux-x86_64.AppImage` | Make it executable and run it |
| | `whilo-trace_*_amd64.deb` | Debian, Ubuntu and derivatives |
| macOS (Apple silicon and Intel) | `whilo-trace-*-macos-universal.dmg` | Drag the app to Applications |
| Command line, Linux and macOS | `whilo-trace-cli-*.tar.gz` | `whilo-trace-cli watch 1.1.1.1` |

The app files include the places database of the route map (DB-IP Lite, about 130 MB unpacked); the command line files do not. Each release has `SHA256SUMS.txt` with the checksums of its files.

## Before the first start

- **Windows.** The files are not signed yet (see the [Code signing policy](https://github.com/Whilo-Labs/whilo-trace#code-signing-policy)), so SmartScreen may say "Windows protected your PC". Choose "More info", then "Run anyway".
- **macOS.** The app is not notarized yet. Open it once, then choose **Open Anyway** in System Settings, Privacy & Security. On macOS 14 and earlier, right-click the app and choose Open instead. Or, once the app is in Applications, run `xattr -dr com.apple.quarantine "/Applications/Whilo Trace.app"` in Terminal; for the command line tool, `xattr -d com.apple.quarantine whilo-trace-cli` in its folder.
- **Linux.** Probes use unprivileged ICMP sockets. If the app reports that probes are unavailable, allow them for your group, for example `sudo sysctl -w net.ipv4.ping_group_range="0 2147483647"`.

## Tested

Tested by the author on Windows 11: the app's automated tests pass, and the new question and the About block were checked in the interface with made-up data. The rest is as in 0.4.0; its [release notes](https://github.com/Whilo-Labs/whilo-trace/releases/tag/v0.4.0) say what has and has not been tried on real machines. If something does not work, please [open an issue](https://github.com/Whilo-Labs/whilo-trace/issues/new/choose).
