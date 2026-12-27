FROM node:22-trixie
# Stand-in for the Amp Orb image: `amp orb bootstrap` records that it ran and stays up.
RUN printf '#!/bin/sh\necho "bootstrap $(date -u +%%FT%%TZ) token=${ORB_TOKEN:+set}" >> /fabric-workspace/bootstrap.log\nexec sleep infinity\n' > /usr/local/bin/amp && chmod +x /usr/local/bin/amp
