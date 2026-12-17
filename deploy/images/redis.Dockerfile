# Redis for the hosted fleet cache, one layer above the official image.
#
# redis:8-alpine is the right base — redis:7-alpine carried four HIGH OpenSSL advisories
# and 8-alpine carries none — but it still ships whatever Alpine packages were current at
# its last rebuild. One `apk upgrade` takes it to zero. Redis itself is untouched.
#
# Pinned by digest (the tag is kept for people). The image's own user, redis (uid 999), is
# made the default: the compose file starts Redis with its own entrypoint, which skipped the
# official image's step down from root, so before 0.3.113 Redis ran as root.
FROM redis:8-alpine@sha256:2bde1a2433be5f310d1be735ac9024348caee9e03de84e20f17bc324d8c04177
RUN apk --no-cache upgrade
USER 999
