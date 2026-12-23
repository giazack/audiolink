# AudioLink

Streams **all system audio** from a source Linux PC (no speakers attached)
to a speaker PC via a small authenticated TCP link.

One Rust binary, two roles:

- **`recv`** on the speaker PC: listens on the configured address (port 47830), after authentication starts `paplay`
  on the default sink (the C-Media USB device connected to the speakers).
- **`send`** on the source PC: after authentication starts `parec` on the default sink monitor
  and sends the PCM stream over TCP to the receiver.

Fixed audio format: **s16le, 48 kHz, 2 channels**, 1920-byte chunks (10 ms). Measured
end-to-end latency on the LAN: **~27 ms** between the two monitors (about 21 ms real after
correcting the ~4–5 ms clock offset), jitter < 1 ms; it was ~150 ms before optimization.
`recv` sends `AUTH_OK` only after starting `paplay`, so no audio backlog forms at session
start. Adjust the volume on the speakers PC (e.g. `pactl set-sink-volume @DEFAULT_SINK@ 80%`).

## Audio requirements

No physical sound card is needed on **both** PCs: each PC only needs a running
PipeWire/PulseAudio daemon with at least one sink (output device).

- **Source PC:** any sink works, including the virtual `auto_null` sink — no speakers or
  sound card required. AudioLink captures `<default sink>.monitor`, i.e. everything the
  system plays into that sink. No microphone is needed.
- **Speaker PC:** needs an output device connected to the speakers (USB DAC, onboard,
  HDMI or Bluetooth). No microphone is needed.

If the source PC has no sink at all, create a virtual one before running `audiolink setup`:

```bash
pactl load-module module-null-sink sink_name=audiolink_null
pactl set-default-sink audiolink_null
```

When the source's default sink changes, capture follows it automatically; to pin a specific
monitor, set `monitor=<name>.monitor` in `~/.config/audiolink/config.toml` or pass
`audiolink send --monitor <name>.monitor`.

## Setup for another person (guided)

No need to edit systemd units, IP addresses or token files by hand. On the PC with the
speakers, run:

```bash
audiolink setup
```

Choose `[1] This PC plays audio`, confirm the detected output and network address, then
copy the printed command and pairing code to the other PC:

```bash
audiolink setup --join <SPEAKER_IP>:47830
# paste the 64-character pairing code when prompted (input is hidden)
```

`setup` writes `~/.config/audiolink/config.toml` (0600), saves the token in
`~/.config/audiolink/token` (0600), installs the binary and a generic systemd unit that
reads the configuration (`--config`), enables the service at boot with
`systemctl --user enable` + `loginctl enable-linger`, restarts it and checks that audio
is connected. If anything is wrong, `audiolink status` reports role, addresses, service
state, linger and recent logs **without ever printing the token**.

The pairing code is read from stdin with echo disabled: it never appears in shell history,
`ps` or the journal. Explicit CLI flags (`--listen`, `--connect`, `--sink`, `--monitor`,
`--chunk-bytes`, `--token-file`) override values from `config.toml`.

## Installation already performed

Shared token in `~/.config/audiolink/token` (0600, directory 0700), identical on both
machines. User systemd services enabled: `audiolink-recv.service` on the speaker PC,
`audiolink-send.service` on the source PC, with `loginctl enable-linger` so they start at boot
even without login.

```bash
# status
systemctl --user status audiolink-recv      # on the speaker PC
systemctl --user status audiolink-send      # on the source PC
journalctl --user -u audiolink-recv -f
journalctl --user -u audiolink-send -f

# restart / stop
systemctl --user restart audiolink-send
systemctl --user stop audiolink-send
```

## Manual commands

```bash
audiolink setup                          # guided setup on both PCs
audiolink status                         # human-readable status
audiolink token generate                 # generate the token (without --force it will not overwrite)
audiolink recv                           # speaker PC (default 127.0.0.1:47830)
audiolink send                           # source PC (default 127.0.0.1:47830)
audiolink send --monitor auto_null.monitor --connect 127.0.0.1:47830
audiolink recv --sink alsa_output.usb-... --listen 127.0.0.1:47830
```

To rotate the token: stop both services, run `audiolink token generate --force` on the speaker PC,
copy the file to the source PC with permissions 600, then restart the services.

## Install from the .deb package (Debian/Ubuntu)

Download the ready-made package from the [v0.1.0 release](https://github.com/giazack/audiolink/releases/tag/v0.1.0)
(verify it with `SHA256SUMS` from the same release):

```bash
wget https://github.com/giazack/audiolink/releases/download/v0.1.0/audiolink_0.1.0-1_amd64.deb
wget https://github.com/giazack/audiolink/releases/download/v0.1.0/SHA256SUMS
sha256sum -c SHA256SUMS
sudo dpkg -i audiolink_0.1.0-1_amd64.deb
```

This installs `/usr/bin/audiolink`, the systemd user units and the docs; `pulseaudio-utils`
(`pactl`, `parec`, `paplay`) is pulled in as a dependency. Then run `audiolink setup` on
both PCs to pair them and enable autostart at boot.

## Building (Rust, on a machine with cargo)

```bash
cargo test
cargo build --release
sudo install -Dm755 target/release/audiolink /usr/bin/audiolink
```

Or build the Debian package from a release binary:

```bash
packaging/deb/build-deb.sh target/release/audiolink dist
sudo dpkg -i dist/audiolink_0.1.0-1_amd64.deb
```

Then run `audiolink setup` on both PCs.

## Security and limits

- The 256-bit token never travels in clear text: HMAC-SHA256 challenge-response handshake
  with fresh nonces and distinct direction labels, constant-time comparison, a single
  generic pre-auth error, one active session replaced only after authentication.
- `recv` binds by default to the configured literal IP (loopback until `audiolink setup` detects the LAN address), not `0.0.0.0`; at most 4 concurrent
  handshakes with an absolute 3 s deadline; headers and lengths are strictly validated.
- **Audio travels in clear text on the LAN with no per-frame MAC**: the protocol
  authenticates the endpoints and checks frame sequence numbers, but does not encrypt or
  authenticate each audio chunk. This is acceptable on a trusted home LAN; on an untrusted
  network use a tunnel (WireGuard / SSH / Tailscale) with `recv` bound to the tunnel IP,
  which also provides confidentiality and integrity.
- Bounded buffers and *drop-oldest*: if `paplay` slows down or stops, `recv` keeps reading
  the socket and discards stale PCM (also from the `paplay` pipe, preserving stereo sample
  alignment) instead of accumulating permanent latency in TCP buffers; a drop is logged at
  most once every 10 s. If the stall lasts more than 2 s, the session is closed and `send`
  reconnects cleanly. After a 0.8 s pause, latency returns to the ~25–27 ms baseline.
- If the source PC suspends or the network drops, `send` reconnects automatically with
  1→2→5 s backoff; if `parec` produces no data for 2 s, it is restarted.

## License

MIT — see [LICENSE](LICENSE). Provided "as is", without warranty or liability.
