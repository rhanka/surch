#!/usr/bin/env bash
set -euo pipefail
chart=charts/surch
digest="sha256:$(printf 'a%.0s' {1..64})"
values=(--set-string "image.digest=$digest" --set persistence.storageClass=fast,persistence.size=37Gi)
helm lint "$chart" "${values[@]}"
helm template smoke "$chart" "${values[@]}" | DIGEST="$digest" node -e '
  const assert = require("node:assert/strict");
  const docs = require("js-yaml").loadAll(require("node:fs").readFileSync(0, "utf8"));
  const claim = docs.find(d => d.kind === "PersistentVolumeClaim");
  assert.ok(claim, "missing persistent volume claim");
  assert.equal(claim.metadata.annotations["helm.sh/resource-policy"], "keep");
  assert.deepEqual(claim.spec.accessModes, ["ReadWriteOnce"]);
  assert.equal(claim.spec.storageClassName, "fast");
  assert.equal(claim.spec.resources.requests.storage, "37Gi");
  const deployment = docs.find(d => d.kind === "Deployment").spec;
  assert.equal(deployment.replicas, 1);
  assert.equal(deployment.strategy.type, "Recreate");
  const pod = deployment.template.spec;
  assert.equal(pod.terminationGracePeriodSeconds, 120);
  const server = pod.containers[0];
  assert.equal(server.image, "ghcr.io/rhanka/surch@" + process.env.DIGEST);
  const volume = pod.volumes.find(v => v.persistentVolumeClaim.claimName === claim.metadata.name);
  const mount = server.volumeMounts.find(m => m.name === volume.name);
  assert.equal(mount.mountPath, "/var/lib/surch");
  assert.deepEqual(server.env.filter(e => e.name === "SURCH_DATA_DIR"),
                   [{name:"SURCH_DATA_DIR", value:mount.mountPath}]);
  assert.equal(pod.securityContext.fsGroup, 65532);
  for (const group of ["requests", "limits"])
    for (const key of ["cpu","memory"]) assert.ok(server.resources[group][key]);
  assert.equal(pod.automountServiceAccountToken, false);
  assert.equal(server.startupProbe.httpGet.path, "/_cat/indices?h=index");
  assert.equal(server.startupProbe.timeoutSeconds, 3);
  assert.equal(server.startupProbe.periodSeconds * server.startupProbe.failureThreshold, 600);
  assert.equal(server.readinessProbe.httpGet.path, server.startupProbe.httpGet.path);
  assert.equal(server.livenessProbe.httpGet.path, "/");
'
for invalid in "" "image.digest=latest" "image.digest=sha256:bad" "image.digest=$digest,replicaCount=2"; do
  if helm template smoke "$chart" --set "$invalid" >/dev/null 2>&1; then
    echo "Accepted invalid chart values: $invalid" >&2
    exit 1
  fi
done
helm template smoke "$chart" --set-string "image.digest=$digest" --set persistence.existingClaim=recovered,terminationGracePeriodSeconds=360 \
  --set probes.startup.failureThreshold=360,probes.startup.timeoutSeconds=5 |
  node -e '
    const assert = require("node:assert/strict");
    const docs = require("js-yaml").loadAll(require("node:fs").readFileSync(0, "utf8"));
    assert.ok(!docs.some(d => d.kind === "PersistentVolumeClaim"));
    const pod = docs.find(d => d.kind === "Deployment").spec.template.spec;
    assert.equal(pod.terminationGracePeriodSeconds, 360);
    assert.equal(pod.containers[0].startupProbe.failureThreshold, 360);
    assert.equal(pod.containers[0].startupProbe.timeoutSeconds, 5);
    assert.equal(pod.volumes[0].persistentVolumeClaim.claimName, "recovered");
  '
