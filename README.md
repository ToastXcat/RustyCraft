# RustyCraft

A local web dashboard for running a [SteelMC](https://github.com/Steel-Foundation/SteelMC) Minecraft server.

## Features

- Download, start, stop, restart and update SteelMC
- Live console with commands
- Backups and restore
- File manager
- Optional [playit.gg](https://playit.gg) tunnel
- Auto update and download progress

## Run

Install [Rust](https://rustup.rs), then:

```sh
cargo run --release
```

Open <http://localhost:3000>. Run the command from the project folder, where server data is stored.

## Notes

- SteelMC is pre-alpha. Keep backups.
- The dashboard has no password. Do not expose port 3000 to the internet.
- Automatic playit.gg setup supports Windows and Linux.
- Not affiliated with SteelMC, playit.gg, Mojang or Microsoft.
