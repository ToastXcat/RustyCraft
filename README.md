# RustyCraft

A local web dashboard for running Minecraft servers on your own computer.

## Features

- Multiple servers: SteelMC, Pumpkin, Paper, Purpur, Fabric and vanilla
- A version selector for each server
- Start, stop, restart and update, with a live console
- Backups, restore and a file manager
- Optional playit.gg tunnel with its own console

## Install (Debian)

You need [Rust](https://rustup.rs) and these packages:

```sh
sudo apt install git build-essential cmake pkg-config libssl-dev
```

Paper, Purpur, Fabric and vanilla also need Java. New Minecraft versions need Java 25.

Download the zip from Releases, unzip it, then run this inside the folder:

```sh
cargo run --release
```

Open <http://localhost:3000>.

## How to use

1. Click **+ New server**, then pick a name and type.
2. Choose a version, or keep **Latest version**.
3. Click **Download**, then **Start**.
4. To let friends join, start playit.gg, approve the link and create a Minecraft tunnel on playit.gg.

## Notes

# Optional

## Start and stop commands (Linux)

This adds `rustycraft-start` and `rustycraft-stop` to your terminal. It assumes RustyCraft is in `~/RustyCraft`, so change that path if yours is elsewhere. Run this once:

```sh
sudo apt install curl

cat > ~/.rustycraft.sh <<'EOF'
rustycraft-start() {
  if pgrep -x rustycraft >/dev/null; then echo "Already running."; return; fi
  (cd "$HOME/RustyCraft" && cargo build --release &&
    { nohup ./target/release/rustycraft > rustycraft.log 2>&1 & } &&
    echo "Open http://localhost:3000")
}
rustycraft-stop() {
  curl -s -X POST http://localhost:3000/api/stop; echo
  curl -s -X POST http://localhost:3000/api/playit/stop; echo
  pkill -x rustycraft && echo "RustyCraft stopped."
}
EOF

grep -q rustycraft.sh ~/.bashrc || echo '. ~/.rustycraft.sh' >> ~/.bashrc
. ~/.rustycraft.sh
```

### Start

```sh
rustycraft-start
```

Then open <http://localhost:3000>, pick your server and click **Start**. RustyCraft keeps running if you close the terminal.

### Stop

```sh
rustycraft-stop
```

This stops your Minecraft server, playit.gg and RustyCraft.

- Only one server runs at a time.
- Pumpkin may need to build from source, which takes a long time.
- The dashboard has no password, so don't expose port 3000 to the internet.
- Back up your worlds before changing versions.
- Not affiliated with Mojang, Microsoft, playit.gg or any server project.
