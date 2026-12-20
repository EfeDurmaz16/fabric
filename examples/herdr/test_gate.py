"""Verify capability and upstream limits without any external requests."""
import http.client
import unittest
from unittest.mock import patch

from gate import MODEL, gateway


class Gate(unittest.TestCase):
    def test_only_bound_job_and_model(self):
        with patch("gate.http.client.HTTPSConnection") as upstream, gateway("issuer") as (port, key):
            def post(secret, model, path="/v1/responses"):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
                try:
                    conn.request("POST", path, '{"model":"' + model + '"}',
                                 {"Authorization": "Bearer " + secret})
                    response = conn.getresponse()
                    response.read()
                    return response.status
                finally:
                    conn.close()

            self.assertEqual(post("wrong", MODEL), 403)
            self.assertEqual(post(key, "other"), 403)
            self.assertEqual(post(key, MODEL, "/other"), 403)
            upstream.assert_not_called()
            reply = upstream.return_value.getresponse.return_value
            reply.status = 200
            reply.getheader.return_value = 'text/event-stream'
            reply.read1.return_value = b''
            for _ in range(4):
                self.assertEqual(post(key, MODEL), 200)
            self.assertEqual(post(key, MODEL), 403)
            self.assertEqual(upstream.call_count, 4)
