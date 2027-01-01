# TinCan

**Private, end-to-end encrypted chat and unlimited-size file sharing directly over Tailscale — built in pure Rust + Slint.**

Two cans and a string, upgraded to WireGuard + ChaCha20-Poly1305.

## Features

- **Automatic Tailscale Detection & Guided Setup**: Discovers visible Tailnet devices (with device owner labels) for chats and groups, and guides new users through Tailscale installation, sign-in, and firewall / ShieldsUp onboarding.
- **Invitation Links**: Combine a TinCan chat or group code with a one-time Tailscale user invitation. No API key is required.
- **Direct Messages & Group Chats**: Pure peer-to-peer with a local SQLite history and automatic offline outbox — messages queue locally if a friend is offline and deliver automatically as soon as they reconnect.
- **Inline Images, Animated GIFs & Rich Formatting**: Images (PNG, JPG, WebP) and animated GIFs under 25 MB auto-download and render inline in chat bubbles, with **Ctrl+V** clipboard image paste, an emoji picker, Markdown/code formatting, and system monospace rendering for code blocks and ASCII art.
- **Unlimited File Size Sharing (Per-Recipient Opt-In)**: Share files of any size (MB, GB, TB). TinCan announces a file offer without uploading anything; every recipient in a DM or Group Chat independently chooses **Download** or **Decline**. Accepted files stream directly peer-to-peer in 256 KiB chunks straight to disk with constant RAM usage, resume/cancel support, and full BLAKE3 integrity verification.
- **Double End-to-End Encryption**: All traffic travels inside Tailscale's WireGuard tunnel (hiding content from ISPs and intermediaries) **and** is additionally encrypted at the app layer with an Ed25519-authenticated ephemeral X25519 handshake + ChaCha20-Poly1305 AEAD.
- **Cross-Platform Native Desktop App**: Runs on **Linux, macOS, and Windows** from a single Rust + Slint codebase with an iMessage-inspired dark/light interface, optional **Launch at Login** (minimized to tray), and a built-in **Auto-Updater** with silent tray relaunch and What's New release notes.

## Connecting with friends

Choose the display name your contacts see on first launch. You can change it in **Settings → General**.

### Already on the same network

Open **New chat → Devices**, **New group**, or **Add people** in an existing group. Select the device your friend uses for TinCan. No invite is needed. Tailscale lists visible devices, so someone with multiple computers may appear more than once. For the first connection, both people should have TinCan open and the network must allow the connection (default TCP port 48721). Connecting a new device also creates a direct conversation.

### Inviting someone new

1. In **New chat → Invite** or a group’s **Add people → Share link**, leave **Include a Tailscale invitation** enabled.
2. Open **Tailscale users**. An owner, admin or IT admin can choose **Invite external users → Copy invite link**, select **Member** and generate a [one-time Tailscale user invitation](https://tailscale.com/docs/features/sharing/how-to/invite-any-user).
3. Paste the URL in TinCan and choose **Copy combined link**. Share it privately with one trusted person. This grants network access under your Tailscale access rules. Generate a fresh Tailscale link for each person.
4. Your friend opens the link in TinCan or pastes it in **I have an invite** or **New chat → Join**. They review the sender, choose a display name and confirm. If needed, they accept the network invitation in their browser, install Tailscale and sign in with the same account.
5. Keep TinCan open. It checks for the inviter’s device and the devices in the group. Once visible, the chat opens automatically. If the app quits during setup, reopen the original link. If the network invitation was already accepted, select that network in Tailscale.

Turn off **Include a Tailscale invitation** to share only a TinCan link or code. Existing `tc-` and `tincan1-` codes work in **New chat → Join**.

### Opening links on Linux

After building or installing TinCan, run `crates/tincan-app/linux/register-links /absolute/path/to/tincan-app` once for that executable. It registers a per-user desktop handler for `tincan://` links. Repeat after moving the executable. It targets the normal profile, including when minimized to the tray. A separate demo or named profile can receive a pasted link. On other platforms or in messengers that block custom links, copy and paste into TinCan.

## Workspace Layout

- `crates/tincan-core` — Pure Rust engine: Tailscale detection/setup, Ed25519/X25519/ChaCha20-Poly1305 crypto, `tc-` and legacy `tincan1-` invite codes, SQLite persistence + offline outbox, P2P TCP protocol, and unlimited-size streaming file transfers.
- `crates/tincan-app` — Native Slint desktop app (`ui/theme.slint`, `ui/components.slint`, `ui/main.slint`, `src/main.rs`).

## Running Locally

```bash
# Run TinCan
cargo run -p tincan-app

# Run core integration tests (crypto, invites, P2P DM + opt-in file streaming)
cargo test --workspace
```

### Testing Two Instances Side-by-Side

With Tailscale connected, you can launch two separate local profiles on the same machine to test invites, DMs, group chats, and on-demand file transfers. Turn off **Include a Tailscale invitation** and paste the TinCan code in the other window.

```bash
cargo run -p tincan-app -- --profile Alice
cargo run -p tincan-app -- --profile Bob
```

## Cross-Platform Build

```bash
cargo build --release -p tincan-app
```

Outputs a single native binary (`target/release/tincan-app` on Linux/macOS or `target/release/tincan-app.exe` on Windows).
