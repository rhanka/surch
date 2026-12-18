#!/usr/bin/env bash
set -euo pipefail
# Inspect the image token itself, including stages with a platform flag.
awk '
  toupper($1) == "FROM" {
    stages++
    image = ($2 ~ /^--platform=/ ? $3 : $2)
    split(image, parts, "@")
    if (parts[1] !~ /:[^/:]+$/ || parts[2] !~ /^sha256:[0-9a-f]+$/ ||
        length(parts[2]) != 71 || image != parts[1] "@" parts[2]) {
      print FILENAME ":" NR ": expected image:tag@sha256:<64 hex digits>: " $0
      bad = 1
    }
  }
  END { exit (bad || !stages) }
' "${1:-Dockerfile}"
