# Kubernetes deployment

The example targets the `immich-partner-sync` namespace. The CronJob starts suspended with `--dry-run`. Render the manifests locally before putting them in a directory watched by a GitOps controller. The example creates a cluster-scoped PersistentVolume and expects a Secret that you supply.

## Build and review locally

From the repository root, use a local Docker Engine with BuildKit. The build downloads only public build inputs; the smoke containers use no network.

```sh
env -u DOCKER_CONTEXT docker --host unix:///var/run/docker.sock buildx build \
  --builder default --load --tag immich-partner-sync:local .
sh tests/packaging/smoke.sh immich-partner-sync:local

kubectl kustomize deploy/kubernetes
sh tests/packaging/check.sh
```

The manifest check uses `kubectl kustomize`, Python yq (the jq wrapper) and jq. It needs no kubeconfig, discovery or network. If you have kubeconform and a local strict schema bundle matching the target Kubernetes version, you can also validate the rendered objects against the API schema offline:

```sh
kubectl kustomize deploy/kubernetes |
  kubeconform -strict -summary -schema-location '/path/to/local/schemas/{{.ResourceKind}}{{.KindSuffix}}.json'
```

The image uses digest-pinned Rust and Debian bases, `Cargo.lock`, signed package indexes at fixed Debian snapshots, and a checksum-pinned ExifTool 13.68 archive. FFmpeg and ExifTool are both in the runtime image. The smoke check exercises ExifTool validation and FFmpeg still and motion decoding on synthetic media.

## Prepare a dry-run rollout separately

1. **Image and route.** Replace the placeholder image with a reviewed digest for the selected node's architecture, for example `ghcr.io/sveatlo/immich-partner-sync@sha256:<digest>`. For the default HTTPS route, set `server_url` to an HTTPS origin with a trusted certificate and no `/api` suffix. Its DNS answer must be the dedicated Immich HTTPS address; replace `192.0.2.10/32` with that single destination. Do not substitute a shared ingress address that also serves unrelated applications. Keep the port at TCP 443 or update both the origin and policy to match.
2. **Policy.** The policy allows only that address and TCP/UDP 53 to pods labeled `k8s-app: kube-dns` in `kube-system`. Confirm the actual resolver, service DNAT and CNI behavior before enabling the job. A policy that cannot select the actual DNS backend or see the correct destination IP should fail closed; adapt the narrow selectors to the environment, not to an unrestricted CIDR. Other policies selecting a pod can add allowed traffic, and standard NetworkPolicy does not filter DNS queries, TLS hostnames or paths. It also has node-traffic exceptions. Do not rely on this example if the actual route or CNI cannot enforce the intended isolation.
3. **Journal.** On the chosen node, prepare `/var/lib/immich-partner-sync` on a durable local POSIX filesystem such as ext4 or XFS. Make the dedicated directory writable by UID/GID `65532:65532` (start with mode `0700`), and replace `node.example.invalid` with that node's `kubernetes.io/hostname` label. Check both file locking and durable writes on the selected filesystem; do not use NFS. The PV and claim are explicitly bound with no default storage class. `Retain` and the Argo prune/delete settings protect against automatic removal, not node or disk loss. The job cannot fail over to another node. Keep the same volume and journal path for all apply runs.
4. **Config and keys.** Set each account’s `user_id` and `send_album_id`. The job uses the private album’s ID, not its name. For custom names, build from this checkout instead of using the `0.2.0` image. Create the `immich-partner-sync` namespace if it does not exist. Then provision a Secret named `immich-partner-sync-keys` in that namespace through the approved secret workflow outside this example. The key names must be `a` and `b`; the pod mounts just those two files read-only, with group read access for GID 65532. Start with `user.read`, `album.read`, and `asset.read` on both keys. No key belongs in the manifest, image, config JSON or command line.
5. **Dry-run.** Review the rendered resources again with `suspend: true` and `--dry-run`. Only after installation is separately approved, run a single Job from the suspended CronJob template and review its status and both direction summaries. A potential candidate has not passed media checks. Confirm the dry-run did not open the journal or mutate either Send album. Leave the schedule suspended until the routing, storage, scopes and egress are checked. The emptyDir holds only temporary media, below the private `$TMPDIR`; it is discarded with the Job pod. No Immich volumes or database credentials are mounted.

## Optional in-cluster HTTP

If you trust the cluster network with cleartext API keys and media, you can use the Immich Service instead of the HTTPS route in step 1. Set these top-level fields in `config.json`:

```json
{
  "server_url": "http://photo-api.media.svc.cluster.local.:2283",
  "allow_http": true
}
```

Replace `photo-api`, `media` and `2283` with the Service name, namespace and port. The final dot makes the [DNS name](https://kubernetes.io/docs/concepts/services-networking/dns-pod-service/) absolute so the pod resolver skips search suffixes. The client ignores proxies and does not follow redirects.

`allow_http` permits HTTP for any hostname or IP address, not just Kubernetes Services. Confirm the Service routes only to the intended Immich pods. Replace the example HTTPS egress rule with one for those pods and their target port, keeping the namespace and pod selectors in the same peer. Keep the DNS rule. Verify your network plugin enforces the policy after Service address translation before running the job.

Choose the origin before the first apply. The journal binds to it, so switching from HTTPS to HTTP later will fail the journal check.

## Apply opt-in and upgrades

Apply is experimental. Validate the [v4.0.1 contract](../../tests/integration/README.md) with disposable accounts before any approved apply rollout. For an explicit opt-in, keep the schedule suspended, issue separate apply keys for both accounts with the dry-run scopes plus `asset.download`, `asset.edit.get`, `asset.upload`, `asset.view`, and `albumAsset.delete`, and never grant `asset.delete`. Replace the Secret and change only the final argument to `--apply`. Review again and run one supervised apply on the disposable instance, checking the journal is created on the PVC and inspecting both accounts before enabling scheduling. Set `suspend: false` only after a separate review of that result. A deadline or interruption can leave an item pending for review; do not erase the journal or retry by changing its path.

The example sets `activeDeadlineSeconds: 1200` from [Job start](https://kubernetes.io/docs/reference/kubernetes-api/workload-resources/job-v1/) and `apply_budget_seconds: 900` from CLI process start. The 300-second difference is startup headroom, not a guarantee. The CLI defers new uploads when too little time remains; it does not stop reads, confirmation or cleanup at the cutoff. Omit the optional budget to leave native apply without a run-level upload cutoff. A long Job can skip the next five-minute tick. Keep `concurrencyPolicy: Forbid`; do not allow overlap to catch up.

For an upgrade, suspend scheduling and wait for every active or manually started Job to finish. Back up the quiesced journal directory securely before changing the image digest or migrating storage. Review the rendered diff for changes to arguments, claims, routing or scopes. Dry-run the new image first, keeping the same claim, journal path and account/album bindings. Dry-run does not test journal migrations: check apply on a disposable rehearsal before resuming the schedule. Do not downgrade against a migrated journal without verifying compatibility, or restore a stale journal without reconciling deliveries that occurred after its backup.

References: [Kubernetes local volumes](https://kubernetes.io/docs/concepts/storage/volumes/#local), [NetworkPolicy](https://kubernetes.io/docs/concepts/services-networking/network-policies/), [CronJob scheduling](https://kubernetes.io/docs/concepts/workloads/controllers/cron-jobs/), [Debian Snapshot](https://snapshot.debian.org/).
