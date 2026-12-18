#!/usr/bin/env bash
set -euo pipefail
# With explicit paths, check just those files (also useful for fixtures).
if (( $# == 0 )); then
  mapfile -d '' -t paths < <(git ls-files -z --cached --others --exclude-standard -- \
    ':(icase,glob)**/Dockerfile' ':(icase,glob)**/Dockerfile.*' ':(icase,glob)**/*.Dockerfile' \
    ':(exclude,icase,glob)**/*.dockerignore')
  (( ${#paths[@]} > 0 ))
  set -- "${paths[@]}"
fi

for file in "$@"; do
  awk '
    function check(image, allow_number, parts) {
      gsub(/["\047]/, "", image)
      if (tolower(image) in named || image == "scratch" ||
          (allow_number && image ~ /^[0-9]+$/ && image+0 < stages)) return
      if (split(image, parts, "@") != 2 || parts[1] !~ /:[^/:$]+$/ ||
          parts[2] !~ /^sha256:[0-9a-f]+$/ || length(parts[2]) != 71) {
        print FILENAME ":" FNR ": expected image:tag@sha256:<64 hex digits>: " image > "/dev/stderr"
        bad = 1
      }
    }
    /^[[:space:]]*(#|$)/ { next }
    {
      sub(/\r$/, "")
      if (sub(/\\[[:space:]]*$/, "")) { pending = pending $0; next }
      $0 = pending $0
      pending = ""
      op = toupper($1)
      if (op == "FROM") {
        check($(2 + (tolower($2) ~ /^--platform=/)), 0)
        stages++
        if (toupper($(NF-1)) == "AS") named[tolower($NF)] = 1
      }
      if (op == "COPY" || op == "RUN") {
        for (i = 2; i <= NF && $i ~ /^--/; i++) {
          flag = $i
          gsub(/["\047]/, "", flag)
          if (op == "COPY" && tolower(flag) ~ /^--from=/) check(substr(flag, 8), 1)
          if (op == "RUN" && tolower(flag) ~ /^--mount=/) {
            n = split(substr(flag, 9), opts, ",")
            for (j = 1; j <= n; j++)
              if (tolower(opts[j]) ~ /^from=/) check(substr(opts[j], 6), 1)
          }
        }
      }
    }
    END { exit (bad || !stages || pending != "") }
  ' "$file"
done
