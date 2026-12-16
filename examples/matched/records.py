"""Verify stable JSON encoding of records with Unicode and binary payloads."""
import base64
import hashlib
import json

EXPECTED = "9d45c7aed642b92fd97e986004b8405f36e119346d710bb227ca025752c04474"


def check():
    digest = hashlib.sha256()
    for i in range(120_000):
        payload = hashlib.sha256(i.to_bytes(4, "big")).digest()
        row = {
            "id": i,
            "name": f"Test {i} / λ\n",
            "tags": [i % 7, None, i % 2 == 0],
            "data": base64.b64encode(payload).decode("ascii"),
        }
        encoded = json.dumps(row, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
        parsed = json.loads(encoded)
        if parsed != row or list(parsed) != sorted(row):
            raise AssertionError((i, "round trip"))
        if base64.b64decode(parsed["data"], validate=True) != payload:
            raise AssertionError((i, "payload"))
        digest.update(encoded.encode("utf-8"))
    return digest.hexdigest()
