"""Local-only status fixtures for the no-GitHub-Actions readiness probe."""

import contextlib
import json
import socket
import struct
import threading
import unittest
from unittest.mock import patch

import check_server_ready as ready


@contextlib.contextmanager
def status_server(protocol=5, label="IndustrialRust1710 vanilla-only prototype", malformed=False, document=None):
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    listener.settimeout(3)
    port = listener.getsockname()[1]
    errors = []

    def run():
        try:
            connection, _ = listener.accept()
            with connection:
                connection.settimeout(3)
                # Independent 1.7.10 handshake fixture: packet ID, protocol,
                # VarInt UTF-8 host, port, and status next-state.
                expected = b"\x00\x05\x09127.0.0.1" + struct.pack(">H", port) + b"\x01"
                assert ready._read_frame(connection) == expected
                assert ready._read_frame(connection) == b"\x00"  # Status request.
                if malformed:
                    connection.sendall(ready._varint(ready.MAX_STATUS_FRAME + 1))
                else:
                    body = json.dumps(document if document is not None else {
                        "version": {"protocol": protocol, "name": "1.7.10"},
                        "description": {"text": label},
                        "players": {"max": 8, "online": 0},
                    }).encode("utf-8")
                    connection.sendall(ready._frame(b"\x00" + ready._varint(len(body)) + body))
        except Exception as error:
            errors.append(error)
        finally:
            listener.close()

    thread = threading.Thread(target=run)
    thread.start()
    try:
        yield port
    finally:
        thread.join(timeout=4)
        if thread.is_alive():
            raise AssertionError("test server thread did not terminate")
        if errors:
            raise errors[0]


class ReadinessTests(unittest.TestCase):
    def test_host_limit_counts_java_utf16_units(self):
        # Stub connection before DNS: this checks packet validation, not whether
        # these hostnames can actually be resolved or connected to.
        with patch.object(ready.socket, "create_connection", side_effect=OSError("connect reached")) as connect:
            for host in ("界" * 100, "a" * 255, "😀" * 127 + "a"):
                with self.subTest(host_length=len(host)):
                    with self.assertRaisesRegex(OSError, "connect reached"):
                        ready.probe(host, 25565)
            self.assertEqual(connect.call_count, 3)
            for host in ("a" * 256, "😀" * 128):
                with self.subTest(host_length=len(host)):
                    with self.assertRaisesRegex(ValueError, "invalid hostname"):
                        ready.probe(host, 25565)
            self.assertEqual(connect.call_count, 3)

    def test_valid_legacy_status_counts_as_ready(self):
        with status_server() as port:
            self.assertEqual(ready.probe("127.0.0.1", port)["version"]["protocol"], 5)

    def test_malformed_status_json_is_not_ready(self):
        with status_server(document=["not a status object"]) as port:
            with self.assertRaisesRegex(ValueError, "malformed status object"):
                ready.probe("127.0.0.1", port)

    def test_description_requires_a_string(self):
        for bad_description in (["IndustrialRust1710"], None, 42):
            with self.subTest(description=bad_description):
                with status_server(document={
                    "version": {"protocol": 5},
                    "description": {"text": bad_description},
                }) as port:
                    with self.assertRaisesRegex(ValueError, "not IndustrialRust1710"):
                        ready.probe("127.0.0.1", port)

    def test_nan_infinity_and_zero_duration_are_rejected(self):
        for bad in (float("nan"), float("inf"), float("-inf"), 0):
            with self.subTest(duration=bad):
                with self.assertRaises(ValueError):
                    ready.probe("127.0.0.1", 25565, timeout=bad)
                with self.assertRaises(ValueError):
                    ready.wait_for_ready("127.0.0.1", 25565, timeout=bad)
                with self.assertRaises(ValueError):
                    ready.wait_for_ready("127.0.0.1", 25565, interval=bad)

    def test_wrong_protocol_is_not_ready(self):
        with status_server(protocol=47) as port:
            with self.assertRaisesRegex(ValueError, "Protocol 5"):
                ready.probe("127.0.0.1", port)

    def test_other_listener_is_not_ready(self):
        with status_server(label="Another server") as port:
            with self.assertRaisesRegex(ValueError, "not IndustrialRust1710"):
                ready.probe("127.0.0.1", port)

    def test_oversized_response_is_not_ready(self):
        with status_server(malformed=True) as port:
            with self.assertRaisesRegex(ValueError, "frame length"):
                ready.probe("127.0.0.1", port)

    def test_offline_port_expires_without_false_ready(self):
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
        listener.close()
        with self.assertRaises(TimeoutError):
            ready.wait_for_ready("127.0.0.1", port, timeout=0.05, interval=0.01)

    def test_rejects_invalid_cli_inputs(self):
        self.assertEqual(ready.main(["--port", "0", "--timeout", "0.01"]), 1)
        self.assertEqual(ready.main(["--timeout", "0"]), 1)


if __name__ == "__main__":
    unittest.main()
