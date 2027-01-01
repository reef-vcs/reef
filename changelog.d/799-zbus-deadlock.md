section: Security

- The desktop app on Linux moves to zbus 5.19.3, which fixes a deadlock that can stop a D-Bus service from answering until it restarts (RUSTSEC-2026-0752); the one D-Bus service the app runs, which receives a second launch's arguments, registers its one object at start and none while it answers calls, so we know of no way to trigger it there (#799).
