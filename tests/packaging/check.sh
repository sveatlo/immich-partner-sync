#!/bin/sh
set -eu

cd "$(dirname "$0")/../.."
rendered=$(kubectl kustomize deploy/kubernetes)
printf '%s\n' "$rendered" | yq -s -e '
  (map(.kind) | sort) == ["ConfigMap","CronJob","NetworkPolicy","PersistentVolume","PersistentVolumeClaim"] and
  (map({key: .kind, value: .}) | from_entries |
    .CronJob.spec as $cron |
    $cron.jobTemplate.spec as $job |
    $job.template.spec as $pod |
    $pod.containers[0] as $container |
    (.ConfigMap.data["config.json"] | fromjson) as $config | "immich-partner-sync" as $name |
    $cron.schedule == "*/5 * * * *" and
    $cron.concurrencyPolicy == "Forbid" and $cron.suspend == true and
    $cron.startingDeadlineSeconds > 0 and $job.activeDeadlineSeconds == 1200 and
    $job.backoffLimit == 0 and $pod.restartPolicy == "Never" and
    $pod.automountServiceAccountToken == false and $pod.securityContext.runAsNonRoot == true and
    $pod.securityContext.runAsUser == 65532 and $pod.securityContext.runAsGroup == 65532 and
    $pod.securityContext.fsGroup == 65532 and $pod.securityContext.seccompProfile.type == "RuntimeDefault" and
    ($pod.containers | length == 1) and ($pod.initContainers | not) and
    $container.args == ["--config","/etc/immich-partner-sync/config.json","--dry-run"] and
    $container.securityContext == {allowPrivilegeEscalation:false,readOnlyRootFilesystem:true,capabilities:{drop:["ALL"]}} and
    ($container.resources | [.requests,.limits] | all(.cpu and .memory)) and
    $container.resources.requests["ephemeral-storage"] == "1536Mi" and
    $container.resources.limits["ephemeral-storage"] == "2Gi" and
    $config.server_url == "https://immich.example.com" and
    $config.apply_budget_seconds == 900 and
    $config.journal_path == "/var/lib/immich-partner-sync/delivery.sqlite" and
    $config.account_a.api_key_file == "/run/secrets/immich-partner-sync/a" and
    $config.account_b.api_key_file == "/run/secrets/immich-partner-sync/b" and
    ($container.volumeMounts | sort_by(.name)) == [
      {name:"config",mountPath:"/etc/immich-partner-sync",readOnly:true},
      {name:"credentials",mountPath:"/run/secrets/immich-partner-sync",readOnly:true},
      {name:"journal",mountPath:"/var/lib/immich-partner-sync"},
      {name:"scratch",mountPath:"/scratch"}
    ] and
    ($container.env | any(.name == "TMPDIR" and .value == "/scratch/media")) and
    ($pod.volumes | map(.name) | sort) == ["config","credentials","journal","scratch"] and
    ($pod.volumes[] | select(.name=="config") | .configMap.name) == .ConfigMap.metadata.name and
    ($pod.volumes[] | select(.name=="credentials") | .secret) == {
      secretName:"immich-partner-sync-keys", defaultMode:288, items:[{key:"a",path:"a"},{key:"b",path:"b"}]
    } and
    ($pod.volumes[] | select(.name=="scratch") | .emptyDir.sizeLimit) == "1536Mi" and
    ($pod.volumes[] | select(.name=="journal") | .persistentVolumeClaim.claimName) == .PersistentVolumeClaim.metadata.name and
    .PersistentVolumeClaim.metadata.namespace == $name and
    .PersistentVolumeClaim.spec.storageClassName == "" and
    .PersistentVolumeClaim.spec.volumeName == .PersistentVolume.metadata.name and
    .PersistentVolume.spec.claimRef == {name:.PersistentVolumeClaim.metadata.name,namespace:$name} and
    .PersistentVolume.spec.storageClassName == "" and .PersistentVolume.spec.persistentVolumeReclaimPolicy == "Retain" and
    .PersistentVolume.spec.local.path == "/var/lib/immich-partner-sync" and
    (.PersistentVolume.spec.nodeAffinity.required.nodeSelectorTerms | length == 1) and
    .NetworkPolicy.spec.podSelector.matchLabels == $job.template.metadata.labels and
    .NetworkPolicy.spec.policyTypes == ["Ingress","Egress"] and
    (.NetworkPolicy.spec.ingress | length == 0) and
    .NetworkPolicy.spec.egress == [
      {to:[{ipBlock:{cidr:"192.0.2.10/32"}}],ports:[{protocol:"TCP",port:443}]},
      {to:[{namespaceSelector:{matchLabels:{"kubernetes.io/metadata.name":"kube-system"}},podSelector:{matchLabels:{"k8s-app":"kube-dns"}}}],
       ports:[{protocol:"UDP",port:53},{protocol:"TCP",port:53}]}
    ]
  )
'
