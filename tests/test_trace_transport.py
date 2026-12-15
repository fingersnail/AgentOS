"""Transport counters for complete, partial and historically unmarked retry writes."""
import unittest

from q1.trace_run import guest_model_score


class TraceTransportTest(unittest.TestCase):
    def score(self, sent, wire_count, observed=1, attempts=2):
        key = ("lane", "turn", "segment")
        segment = dict(zip(("instance", "turn_id", "segment_id"), key))
        call = dict(segment, status="complete", input_tokens=7, output_tokens=3)
        first = dict(segment=segment, request="request", attempt=1, retry=False,
                     outcome="model.retry", request_bytes_written=11)
        if sent is not None:
            first["request_sent"] = sent
        last = dict(segment=segment, request="request", attempt=2, retry=True, outcome="model.completed")
        summary = dict(completed_turns=1, failed_turns=0, exceptional_attempts=[first, last],
                       model_attempts=attempts, wire_model_requests=wire_count, retries=1)
        return guest_model_score({key:(7, 3)}, [call] * observed, summary, 1)

    def test_partial_write_is_an_attempt_and_not_a_complete_wire_request(self):
        result = self.score(False, 1)
        self.assertEqual((result["missing"], result["duplicate"], result["wrong"]), (0, 0, 0))
        self.assertEqual((result["guest_attempts"], result["accounted_wire_requests"]), (2, 1))
        self.assertGreater(self.score(False, 1, attempts=1)["wrong"], 0)

    def test_sent_and_legacy_retries_require_the_full_wire_count(self):
        for marker in (True, None):
            with self.subTest(marker=marker):
                self.assertEqual(self.score(marker, 2)["wrong"], 0)
                self.assertGreater(self.score(marker, 1)["wrong"], 0)

    def test_failed_peer_turn_does_not_displace_a_closed_partial_retry(self):
        expected = {("a", "turn", "segment"): (7, 3), ("b", "turn", "segment"): (7, 3)}
        segment = dict(instance="a", turn_id="turn", segment_id="segment")
        call = dict(segment, status="complete", input_tokens=7, output_tokens=3)
        first = dict(segment=segment, request="request", attempt=1, retry=False,
                     outcome="model.retry", request_bytes_written=11, request_sent=False)
        last = dict(segment=segment, request="request", attempt=2, retry=True, outcome="model.completed")
        summary = dict(completed_turns=1, failed_turns=1, exceptional_attempts=[first, last],
                       model_attempts=2, wire_model_requests=1, retries=1)
        def score():
            return guest_model_score(expected, [call], summary, 2)
        result = score()
        self.assertEqual((result["missing"], result["wrong"]), (1, 1))
        self.assertEqual(result["unobserved_retry_attempts"], [first])
        self.assertEqual(result["excluded"][0]["attempt"], last)
        for obj, key, changed in ((call, "status", "error"), (call, "segment_id", "other"),
                                  (call, "input_tokens", 8), (last, "request", "different"),
                                  (first, "request_sent", True)):
            original = obj[key]
            obj[key] = changed
            with self.subTest(key=key):
                self.assertEqual(score()["unobserved_retries"], 0)
            obj[key] = original

    def test_provider_call_contradicts_an_unsent_receipt(self):
        result = self.score(False, 2, observed=2)
        self.assertGreater(result["wrong"], 0)
        self.assertTrue(any(d.get("reason")=="provider observed a request marked unsent"
                            for d in result["differences"]))
