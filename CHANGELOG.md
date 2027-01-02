# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [0.4.0] - 2027-01-02

Built against NEB 1.3.0, for the network upgrade at block 72390 of the main network.

- From block 72390 an address that wasn't upgraded no longer takes its Ed25519 signature alone. Its coins show as
  "On hold" for 100 blocks, and you can send them from block 72490.
- From block 72490 your first payment from that address gives it its new key, ML-DSA-65 (FIPS 204) and Ed25519
  together. The address stays the same. That payment takes longer to prepare and its fee is about 0.0007 NEB.
  There's no upgrade step to take.
- "Upgrade my address" stays on the home screen until block 72390. An address closed before that block finishes its
  upgrade as before.

## [0.3.0] - 2026-12-30

- "Upgrade my address" on the home screen: your address takes ML-DSA-65 (FIPS 204) and Ed25519 signatures together,
  and stays the same. It takes two steps, 100 blocks apart, and costs 0.0008 NEB in fees. You can't send from the
  address between the two steps, and you can't undo it.
- Coins at an address in the middle of an upgrade show as "On hold" and no longer count as spendable.

## [0.2.0] - 2026-12-11

- Receive shows a second address for the account once the chain takes it, from block 41940 on the main network:
  63 characters, starting with `neb1q`. You spend its coins with two signatures, ML-DSA-65 (FIPS 204) and Ed25519.
  The standard address stays the default and works as before.
- Send accepts a 63-character address. The chain takes a payment to one from block 41940.
- The balance counts the coins of both addresses.
- Built against NEB 1.2.0, with dependencies at their current releases.

## [0.1.1] - 2026-12-05

- A payment that spends many coins is no longer refused with "fee below 1 base unit per byte": its fee is the
  size of the transaction when that is more than 0.0001 NEB. The Send and Review screens show "from 0.0001 NEB".
- Built against NEB 1.1.0.

## [0.1.0] - 2026-11-18

First release, for Windows and Linux.

- Create a key or import one. The key file is encrypted with a password, in `neb-wallet`'s format.
- Accounts: one per key in the key file. Click the brand to switch accounts, import a key or create one.
- Balance: spendable coins and coins still maturing.
- Receive with the address as text and as a QR code. Send with a review screen that shows the fee.
- The wallet uses a NEB node on the same computer, or the project's public node over HTTPS when none answers. It
  checks that the public node is on the main network.
- The window locks after 5 minutes without activity.

Not in this release: a macOS build, an installer, and executables signed with a vendor certificate (Windows warns
about an unknown publisher).
