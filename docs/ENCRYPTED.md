<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Encrypted disks and partitions

drivesalvage opens LUKS, BitLocker, VeraCrypt and TrueCrypt volumes in a
rescued image **with a key you supply**: your password, passphrase, key
file, BitLocker recovery password or startup key. It then reads the
decrypted volume like any other: `disk files`, `disk extract`, `salvage`,
the app's file pages. Everything stays read-only: the image is never
written, and the decrypted bytes exist only in memory, unless you export
them on purpose (`unlock export`).

Sectors that were never rescued stay unreadable after decryption. A missing
512-byte sector of ciphertext makes its whole encryption sector (512 or
4096 bytes) unreadable; it reads as zeros and is marked bad, so files that
touch it are reported as damaged and never as intact.

## What is supported

| Format | What works |
|---|---|
| LUKS1 | All active key slots; PBKDF2 with SHA-1, SHA-256, SHA-512, RIPEMD-160, Whirlpool and others; AES, Serpent, Twofish, Camellia and Kuznyechik in XTS, CBC (`plain`, `plain64`, `essiv:HASH`, `null` IVs) and ECB |
| LUKS2 | Both header copies (the newer one wins; the other is used when one is damaged or unreadable); PBKDF2, Argon2i and Argon2id key slots with their priorities; encryption sectors of 512 to 4096 bytes; the ciphers above |
| VeraCrypt | Standard and hidden volumes, the backup headers at the end of the volume, PIM, every PRF (SHA-512, SHA-256, BLAKE2s, Whirlpool, Streebog, RIPEMD-160, Argon2id), every cipher and cascade VeraCrypt offers; file containers and partitions; system encryption with `--system` |
| TrueCrypt | With `--truecrypt`: TrueCrypt 7 headers ("TRUE"), its PRFs and iteration counts, its ciphers and cascades |
| BitLocker | Windows 7 and later, and BitLocker To Go: all three metadata copies, AES-CBC with and without the Elephant diffuser (Windows 7), AES-XTS 128 and 256 (Windows 10 and later), 512 and 4096-byte sectors. Opens with the **recovery password** (48 digits), the **user password**, the **startup key** (`.BEK` file), the **recovery key text file** Windows saves, or the clear key of a volume whose protection is suspended |

`drivesalvage unlock info IMAGE` shows which format a volume is (LUKS and
BitLocker have a header; VeraCrypt and TrueCrypt volumes look like random
data and are only recognised by opening them), its cipher, its key slots or
protectors and whether each header or metadata copy is intact. It needs no
key and shows no secrets.

Not supported, with the reason given when you try:

- LUKS2 volumes with authenticated encryption (dm-integrity), or with a
  re-encryption in progress (more than one data segment); LUKS volumes whose
  header is detached (not in the image).
- VeraCrypt keyfiles (they are mixed into the password); give the password.
- BitLocker volumes made by Windows Vista; protectors that need the
  computer's TPM or a smart card (use the volume's recovery password
  instead).
- BitLocker volumes whose encryption or decryption was interrupted are
  opened and read as if fully encrypted, with a note; "used disk space only"
  volumes read their never-used space as noise.

## Giving the key

The key is never taken from the command line or from the environment
(other users can read both). Give it in one of three ways:

```sh
# Prompt on the terminal without echo (the default when nothing else is given):
drivesalvage disk files disk.img --unlock

# The first line of standard input:
drivesalvage unlock test disk.img --partition 2 --password-stdin < secret.txt

# A key file: LUKS key file, BitLocker .BEK startup key, or the
# "BitLocker Recovery Key ....TXT" file Windows saves:
drivesalvage disk extract disk.img --key-file 4381F759-....BEK -o recovered/
```

`--password-stdin` and the prompt take any of: a LUKS passphrase, a
VeraCrypt/TrueCrypt password, a BitLocker user password, or a BitLocker
recovery password (`123456-234567-...`; a typing error in one group is
reported as such before anything is tried). VeraCrypt options: `--pim N`,
`--truecrypt`, `--system` (a system-encrypted boot drive), `--hash PRF` (try
only one PRF; faster). A BitLocker volume with suspended protection opens
with any key input.

Then:

- `drivesalvage unlock test IMAGE [KEY OPTIONS]` tries the key and says what
  it opened: key slot or protector, cipher, header copy, file system inside.
- `drivesalvage disk files|extract|... IMAGE --unlock [KEY OPTIONS]` reads
  the files through the decrypted view, with damaged and intact files as
  for any disk ([DISKFS.md](DISKFS.md)).
- `drivesalvage unlock export IMAGE -o plain.img [KEY OPTIONS]` writes the
  decrypted volume and `plain.img.map` (unrescued sectors are zero in the
  image and bad in the map), for other tools. **plain.img is not
  encrypted**: keep it where the original's encryption would have mattered.
  It is never overwritten without `--force`.

`--partition N` or `--offset BYTES` picks the volume when the image holds
more than one. Every command has `--json`; `export` has `--progress jsonl`
and stops cleanly on Ctrl-C.

The app's core has the same steps (`appcore::encrypted`: find, open with a
typed password or a picked key file, list the files, export).

## What is never done, and why

- **No guessing.** The key you give is tried once against each key slot,
  header copy or protector the volume lists, as the format intends. There
  is no password list, no dictionary, no brute force, no "try variations",
  and no recovery of keys from memory images, hibernation files or swap.
  drivesalvage is for opening your own data with your own key; recovering a
  key you do not have is a different activity with a different legal
  footing, and it is out of scope.
- **No third-party unlock tools** are bundled, called or downloaded, and no
  closed-source component is involved: the readers are written from the
  published format documents (below), in pure Rust.
- **No disc copy protection** (CSS, AACS, BD+, CPRM) is touched; that stays
  permanently out of scope ([SAFETY.md](SAFETY.md)).
- **No writing.** Nothing is written to the image or to any device;
  re-encrypting, changing passwords or adding key slots is not offered.

## Key handling

- Keys and everything derived from them (stretched keys, volume master
  keys) are held in buffers that are zeroed when dropped.
- Keys never appear in output, `--json`, progress lines, error messages,
  the case log, work logs, job folders or reports. What is recorded is
  *which* key slot or protector opened (at most a key file's path is
  recorded, never its contents).
- Key files are read once (at most 8 MiB), passwords from standard input up
  to the first newline (at most 64 KiB); the prompt reads from the
  terminal with echo off.
- A wrong key gives one clear error ("the key does not unlock this
  volume: tried ... once each") and the command ends.

## Damage

- LUKS2 keeps two header copies, BitLocker three metadata copies, VeraCrypt
  a backup header (and one for the hidden volume) at the end of the volume.
  When a copy is unreadable or corrupted the next one is used, and the
  result says so. LUKS1 has one header: if a key slot's key material is
  unreadable that slot is skipped, and another slot may still open.
- Ciphertext the rescue could not read stays unreadable (see the top).

## Testing and provenance

Each reader was written from public format documentation only: the LUKS1
and LUKS2 on-disk format specifications, the VeraCrypt documentation
(volume format, header key derivation, PIM, encryption algorithms) and the
TrueCrypt 7.1a User's Guide, Microsoft's BitLocker documentation, Niels
Ferguson's Elephant diffuser paper, and the libyal "BitLocker Drive
Encryption (BDE) format" document; no other implementation's source was
read ([PROVENANCE.md](PROVENANCE.md)).

Tests: generated volumes of every format (written by `drivesalvage_unlock::testkit`)
with wrong keys, damaged and unreadable headers, hostile bit flips and
truncation, unreadable sectors, and a FAT file system inside LUKS2 and
BitLocker partitions whose files are listed and extracted. Oracles (run by
hand, [TESTING.md](TESTING.md)):

- `crates/unlock/tests/luks-oracle-fixture.sh` makes LUKS1/LUKS2 volumes in
  12 configurations with cryptsetup and compares with what dm-crypt decrypts
  (`DS_LUKS_FIXTURE`), including damaged ext4 volumes whose intact files
  must be byte-identical;
- `crates/unlock/tests/vera-oracle-fixture.sh` does the same with the
  VeraCrypt console (`DS_VERA_FIXTURE`; cascades, PIM, hidden volumes);
- `crates/unlock/tests/bitlk-oracle-fixture.sh` fetches cryptsetup's public
  BitLocker test images (volumes made by Windows; test data, never
  committed) whose decrypted SHA-256 must match (`DS_BITLK_FIXTURE`).

Not tested against volumes made by the real tools: VeraCrypt's Argon2id
(the VeraCrypt console used has no option to make one), TrueCrypt volumes
(tested with generated volumes only), VeraCrypt and TrueCrypt system
encryption, BitLocker volumes made by Windows 11 with 4 KiB sectors other
than the test images, and very large volumes.
