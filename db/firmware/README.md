<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Firmware hashes

YAML files in this folder hold `firmware:` entries: the SHA-256 and size of an
image carved from a vendor's public update package, the revision the drive
reports when it runs it, and where the package came from. **Never** firmware
itself, nor any part of it. See [docs/DB.md](../../docs/DB.md) for the schema
and `drivesalvage firmware hash-package` for making entries.

The seed database ships no firmware hashes: making them needs the vendor's
package, which the project does not download or redistribute. Contributors
add them from packages they obtained themselves.
