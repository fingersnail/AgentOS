"""Offline transport mutations. No VM, control-plane requests or measurements."""
from hashlib import sha256
import json
import unittest

from q1.native_observation import dispatches, language_frames


def frame(data):
    return json.dumps(data).encode() + b"\n"


def sealed(events, loss=None):
    raw = [frame(e) for e in events]
    body = b"".join(raw)
    return raw + [frame(["seal", len(events), len(body), sha256(body).hexdigest(), loss])]


class ObservationTests(unittest.TestCase):
    def test_dispatch(self):
        source = b"command\n"
        row = dict(kind="native-dispatch", activity="job", complete=True,
                   command_sha256=sha256(source).hexdigest(), events=[{}], observation={"raw": [7]})
        raw = frame(row)
        expected = [("job", source)]
        self.assertEqual(dispatches([frame({"kind": "tool"}), raw], expected),
                         [(2, sha256(raw).hexdigest(), row)])
        for stream in ([], [raw, raw], [raw[:-1]], [b'{"kind":"tool",' + raw[1:], raw],
                       [frame(dict(row, kind="tool")), raw]):
            with self.assertRaises(ValueError):
                dispatches(stream, expected)
        for edit in (dict(observation=None), dict(observation={}), dict(activity="other"),
                     dict(complete=1), dict(events=[]), dict(command_sha256=sha256(source[:-1]).hexdigest()),
                     dict(child_pid=2), dict(control_number=1)):
            with self.assertRaises(ValueError):
                dispatches([frame(dict(row, **edit))], expected)
        with self.assertRaises(ValueError):
            dispatches([raw, raw], expected * 2)

    def test_frames(self):
        events = [[1, [0, 0], 0, "begin", [1, 9, "cwd", 0, "stdin"]],
                  [2, [1, 2], 0, "call", []], [3, [1, 2], 2, "return", []],
                  [4, [1, 2], 0, "end", []]]
        raw = sealed(events)
        self.assertEqual(language_frames(raw, 9), events)
        with self.assertRaises(ValueError):
            language_frames(raw, 8)
        for data in (raw[:-1], raw + raw[-1:], [b" " + raw[0], *raw[1:]],
                     sealed(events, "limit"), sealed(events[:-1]), sealed(events[1:]),
                     sealed([events[0], events[2], events[1], events[3]]),
                     sealed([*events[:2], [3, [1, 2], 0, "return", []], events[3]]),
                     sealed([*events[:2], [3, [1, 2], 2, "end", []]]),
                     sealed([events[0], [2, [1, 2], 0, "raise", []], [3, [1, 2], 0, "end", []]])):
            with self.assertRaises(ValueError):
                language_frames(data, 9)
