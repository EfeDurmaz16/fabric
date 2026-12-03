from dataclasses import replace
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock

from fabric_jobs.artifacts import ArtifactDelivery, ArtifactGrant


class ArtifactDeliveryTests(TestCase):
    def test_private_candidate_routes(self):
        marker = b"synthetic-private-canary"
        read = Mock(return_value=marker)
        allowed = ArtifactGrant("candidate-a", "schema", "company", "internal", sha256(marker).hexdigest())
        internal, external = [], []
        delivery = ArtifactDelivery(
            [allowed], {("candidate-a", "schema"): read},
            {("company", "internal"): internal.append,
             ("cloud", "internal"): external.append,
             ("company", "hosted"): external.append},
        )
        for override in ({"destination": "cloud"}, {"harness": "hosted"},
                         {"branch": "sibling"}, {"artifact": "other"}):
            with self.subTest(override=override), self.assertRaises(PermissionError):
                delivery.deliver(replace(allowed, **override))
        read.assert_not_called()
        self.assertEqual(external, [])
        self.assertEqual(internal, [])
        delivery.deliver(allowed)
        self.assertEqual(internal, [marker])

    def test_changed_candidate_file_is_denied_before_delivery(self):
        with TemporaryDirectory() as root:
            candidate = Path(root) / "candidate.patch"
            sink = Path(root) / "accepted.patch"
            original = b"reviewed candidate"
            candidate.write_bytes(original)
            grant = ArtifactGrant("branch", "patch", "review", "local",
                                  sha256(original).hexdigest())
            delivery = ArtifactDelivery(
                [grant], {("branch", "patch"): candidate.read_bytes},
                {("review", "local"): sink.write_bytes},
            )
            candidate.write_bytes(b"unreviewed replacement")
            with self.assertRaisesRegex(PermissionError, "digest mismatch"):
                delivery.deliver(grant)
            self.assertFalse(sink.exists())
            candidate.write_bytes(original)
            delivery.deliver(grant)
            self.assertEqual(sink.read_bytes(), original)
