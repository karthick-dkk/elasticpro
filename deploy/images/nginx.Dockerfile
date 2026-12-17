# nginx for the hosted stack, one layer above the official unprivileged image.
#
# nginxinc/nginx-unprivileged is the nginx project's own build of the official image that runs
# as uid 101 (nginx) from the first process: no root master, no `user` directive, and the
# compiled-in paths it writes to (/var/cache/nginx, /tmp) belong to that user. The stack's
# nginx.conf listens on 8443 inside the container (docker-compose.yml maps LISTEN to it) and
# keeps its pid file and temp files under /tmp, so the container also runs with a read-only
# root file system, every capability dropped and no-new-privileges (CIS Docker 4.1, 5.3, 5.12,
# 5.25).
#
# Pinned by digest (CIS Docker 4.x, image provenance): the tag is kept beside it for people,
# the digest is what is pulled. Moving to a newer upstream build is a one-line change here,
# reviewed like any other.
#
# The `apk upgrade` stays: the upstream image is only rebuilt periodically, so between rebuilds
# it ships Alpine packages that already have fixes. The image also ships four dynamic nginx modules
# (xslt, geoip, image-filter, njs) that are pinned to the nginx version it was built with, which
# keeps `apk upgrade` from ever updating nginx itself (the image's world file also pins
# nginx=<built version>, so nginx is unpinned with `apk add -u`). The stack's nginx.conf loads none of them
# (no load_module), so they are removed: a smaller image and nginx can be patched. No
# configuration is changed and nothing is added.
FROM nginxinc/nginx-unprivileged:1.30-alpine@sha256:f5116ed4606f3eb015dd4a8e28cb9b351476dc0ad4bc6e9f93b19cec130cdf03
USER root
RUN apk --no-cache del nginx-module-xslt nginx-module-geoip nginx-module-image-filter nginx-module-njs \
 && apk --no-cache add -u nginx \
 && apk --no-cache upgrade \
 && ! nginx -v 2>&1 | grep -q "nginx/1.30.6$"
# Back to the unprivileged user before the image is finished: nothing above runs at start.
USER 101
EXPOSE 8443
