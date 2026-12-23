#!/bin/sh
# Builds the stream and installs it on the VPS: deploy/update.sh user@vps
set -eu
host=${1:?usage: $0 user@vps}
target=x86_64-unknown-linux-musl
name=basil-stream-master

cd "$(dirname "$0")/.."
cargo build --release --target $target --bin $name

# Uploaded under another name first, so the stream is down only for the swap.
scp "target/$target/release/$name" "$host:twitch/$name.new"
ssh "$host" "
    set -e
    chmod +x twitch/$name.new
    systemctl --user stop basil-stream
    mv twitch/$name.new twitch/$name
    systemctl --user start basil-stream
    sleep 3
    systemctl --user --no-pager status basil-stream
"
