from dataclasses import replace
from unittest import TestCase
from unittest.mock import Mock

from fabric_jobs.artifacts import ArtifactDelivery, ArtifactGrant


class ArtifactDeliveryTests(TestCase):
    def test_private_candidate_routes(self):
        marker = b"synthetic-private-canary"
        read = Mock(return_value=marker)
        allowed = ArtifactGrant("candidate-a", "schema", "company", "internal")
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
