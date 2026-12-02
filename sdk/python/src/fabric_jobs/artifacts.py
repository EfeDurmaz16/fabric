"""Owner-configured delivery of branch artifacts to named harness destinations."""

from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
from hashlib import sha256


@dataclass(frozen=True)
class ArtifactGrant:
    branch: str
    artifact: str
    destination: str
    harness: str
    sha256: str


class ArtifactDelivery:
    """Construct from trusted owner configuration, never from candidate output.

    Readers and sinks bind identifiers to actual IO. Missing bindings or grants
    fail before opening the source or calling the destination.
    """

    def __init__(
        self,
        grants: Iterable[ArtifactGrant],
        readers: Mapping[tuple[str, str], Callable[[], bytes]],
        sinks: Mapping[tuple[str, str], Callable[[bytes], None]],
    ) -> None:
        self._grants = frozenset(grants)
        self._readers = dict(readers)
        self._sinks = dict(sinks)

    def deliver(self, request: ArtifactGrant) -> None:
        if request not in self._grants:
            raise PermissionError("artifact delivery denied")
        read = self._readers.get((request.branch, request.artifact))
        send = self._sinks.get((request.destination, request.harness))
        if read is None or send is None:
            raise PermissionError("artifact binding missing")
        payload = read()
        if type(payload) is not bytes or sha256(payload).hexdigest() != request.sha256:
            raise PermissionError("artifact digest mismatch")
        send(payload)
