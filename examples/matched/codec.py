"""Exercise streaming decompression and checksum rejection at chunk boundaries."""
import hashlib
import zlib

SIZES = (0, 1, 255, 256, 4095, 4096, 65_535, 65_536, 262_144)
EXPECTED = "e70f132f41c0e037936ae08d4148f51062e5db1596e77b61988dfa85e36b6d40"


def check():
    digest = hashlib.sha256()
    for trial in range(96):
        for size in SIZES:
            source = hashlib.shake_256(trial.to_bytes(4, "big")).digest(size)
            compressed = zlib.compress(source, level=6)
            stream = zlib.decompressobj()
            decoded = b"".join(
                stream.decompress(compressed[i:i + 4096])
                for i in range(0, len(compressed), 4096)
            ) + stream.flush()
            if decoded != source or not stream.eof or stream.unused_data:
                raise AssertionError((trial, size, "round trip"))
            broken = compressed[:-1] + bytes([compressed[-1] ^ 1])
            try:
                zlib.decompress(broken)
            except zlib.error:
                pass
            else:
                raise AssertionError((trial, size, "checksum"))
            digest.update(hashlib.sha256(decoded).digest())
    return digest.hexdigest()
