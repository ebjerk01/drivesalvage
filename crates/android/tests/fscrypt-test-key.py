# SPDX-License-Identifier: GPL-3.0-or-later
# Test-data helper for oracle.sh: put a v2 fscrypt policy with a generated,
# thrown-away key on an empty folder of a mounted test file system (kernel
# ioctls FS_IOC_ADD_ENCRYPTION_KEY and FS_IOC_SET_ENCRYPTION_POLICY as in the
# Linux fscrypt documentation). drivesalvage itself never sees a key.
import fcntl
import os
import struct
import sys

key = os.urandom(64)
arg = bytearray(struct.pack("<II32sII32x", 2, 0, b"", len(key), 0)) + key
fd = os.open(sys.argv[1], os.O_RDONLY)
fcntl.ioctl(fd, 0xC0506617, arg)
policy = struct.pack("<BBBB4x16s", 2, 1, 4, 2, bytes(arg[8:24]))
fcntl.ioctl(fd, 0x800C6613, policy)
os.close(fd)
