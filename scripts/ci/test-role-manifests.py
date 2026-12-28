#!/usr/bin/env python3
"""Render role deployments and assert routing, scaling and isolation contracts.

Requires PyYAML 6.0.3, Helm and kubectl. Does not contact a Kubernetes cluster.
"""
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
CHART = "deploy/helm/asterdrive"


def helm(*args):
    result = subprocess.run(
        ["helm", "template", "asterdrive", CHART, *args],
        cwd=ROOT, capture_output=True, text=True, check=True,
    )
    return [doc for doc in yaml.safe_load_all(result.stdout) if doc]


def check_split(test, docs):
    workloads = [doc for doc in docs if doc["kind"] == "StatefulSet"]
    test.assertEqual(len(workloads), 2)
    roles = {}
    for workload in workloads:
        pod = workload["spec"]["template"]
        role = pod["metadata"]["labels"]["app.kubernetes.io/component"]
        roles[role] = workload
        test.assertEqual(pod["spec"]["containers"][0]["args"], ["serve", role])
        test.assertEqual(workload["spec"]["selector"]["matchLabels"]["app.kubernetes.io/component"], role)
        test.assertEqual(pod["spec"]["containers"][0]["readinessProbe"]["httpGet"]["path"], "/health/ready")
    test.assertEqual(set(roles), {"api", "worker"})
    business = next(doc for doc in docs if doc["kind"] == "Service" and doc["metadata"]["name"] == "asterdrive")
    test.assertEqual(business["spec"]["selector"]["app.kubernetes.io/component"], "api")
    worker_labels = roles["worker"]["spec"]["template"]["metadata"]["labels"]
    test.assertFalse(all(worker_labels.get(key) == value for key, value in business["spec"]["selector"].items()))
    return roles


class RoleManifests(unittest.TestCase):
    def test_managed_environment_aliases_are_rejected_before_rendering(self):
        for key in [
            "ASTER__AUTH.JWT_SECRET",
            "aster__auth__jwt_secret",
            "ASTER__Auth.Jwt_Secret",
            "ASTER__deployment.profile",
            "ASTER__SERVER.START_MODE",
            "ASTER__CACHE.ENDPOINT.PASSWORD",
        ]:
            for source in ["config.extra", "extraEnv"]:
                with self.subTest(key=key, source=source), tempfile.NamedTemporaryFile(mode="w", suffix=".yaml") as values:
                    data = {"config": {"extra": {key: "attacker"}}} if source == "config.extra" else {"extraEnv": [{"name": key, "value": "attacker"}]}
                    yaml.safe_dump(data, values)
                    values.flush()
                    with self.assertRaises(subprocess.CalledProcessError):
                        helm("-f", values.name)

    def test_supplemental_envfrom_keeps_explicit_managed_sources(self):
        with tempfile.NamedTemporaryFile(mode="w", suffix=".yaml") as values:
            yaml.safe_dump({"extraEnvFrom": [{"configMapRef": {"name": "supplemental"}}]}, values)
            values.flush()
            workloads = [doc for doc in helm("-f", values.name) if doc["kind"] == "StatefulSet"]
        container = workloads[0]["spec"]["template"]["spec"]["containers"][0]
        self.assertIn({"configMapRef": {"name": "supplemental"}}, container["envFrom"])
        jwt = next(entry for entry in container["env"] if entry["name"] == "ASTER__AUTH__JWT_SECRET")
        self.assertEqual(jwt["valueFrom"]["secretKeyRef"]["key"], "ASTER__AUTH__JWT_SECRET")
        # Unknown imported keys cannot be inspected by Helm; loader collision
        # rejection tests cover their resolved process environment before startup.

    def test_nonmanaged_supplemental_configuration_is_preserved(self):
        with tempfile.NamedTemporaryFile(mode="w", suffix=".yaml") as values:
            yaml.safe_dump({"config": {"extra": {"ASTER__LOGGING.LEVEL": "info"}}, "extraEnv": [{"name": "ASTER__AUTH__PASSWORD_HASH_MAX_CONCURRENCY", "value": "2"}]}, values)
            values.flush()
            docs = helm("-f", values.name)
        config = next(doc for doc in docs if doc["kind"] == "ConfigMap")
        self.assertEqual(config["data"]["ASTER__LOGGING.LEVEL"], "info")
        workload = next(doc for doc in docs if doc["kind"] == "StatefulSet")
        self.assertIn({"name": "ASTER__AUTH__PASSWORD_HASH_MAX_CONCURRENCY", "value": "2"}, workload["spec"]["template"]["spec"]["containers"][0]["env"])

    def test_default_remains_all_in_one(self):
        docs = helm()
        workloads = [doc for doc in docs if doc["kind"] == "StatefulSet"]
        self.assertEqual(len(workloads), 1)
        self.assertEqual(workloads[0]["spec"]["template"]["spec"]["containers"][0]["args"], ["serve", "all"])
        # Preserve the original immutable selector and keep old, unlabeled Pods routable.
        selector = {"app.kubernetes.io/name": "asterdrive", "app.kubernetes.io/instance": "asterdrive"}
        self.assertEqual(workloads[0]["spec"]["selector"]["matchLabels"], selector)
        self.assertEqual(workloads[0]["spec"]["template"]["metadata"]["labels"]["app.kubernetes.io/component"], "all")
        for doc in docs:
            if doc["kind"] == "Service":
                self.assertEqual(doc["spec"]["selector"], selector)
            elif doc["kind"] == "PodDisruptionBudget":
                self.assertEqual(doc["spec"]["selector"]["matchLabels"], selector)

    def test_independent_resources_and_zero_workers(self):
        roles = check_split(self, helm("--set", "split.enabled=true", "--set", "split.api.replicaCount=3", "--set", "split.worker.replicaCount=0"))
        self.assertEqual(roles["api"]["spec"]["replicas"], 3)
        self.assertEqual(roles["worker"]["spec"]["replicas"], 0)
        resources = lambda role: roles[role]["spec"]["template"]["spec"]["containers"][0]["resources"]
        self.assertNotEqual(resources("api"), resources("worker"))

    def test_hpa_owns_replica_count_and_targets_the_right_role(self):
        docs = helm("--set", "split.enabled=true", "--set", "split.worker.autoscaling.enabled=true")
        roles = check_split(self, docs)
        self.assertNotIn("replicas", roles["worker"]["spec"])
        hpa = next(doc for doc in docs if doc["kind"] == "HorizontalPodAutoscaler")
        self.assertEqual(hpa["spec"]["scaleTargetRef"]["name"], roles["worker"]["metadata"]["name"])

    def test_role_names_respect_kubernetes_length_limits(self):
        docs = helm("--set", "split.enabled=true", "--set-string", "fullnameOverride=" + "a" * 63)
        for doc in docs:
            self.assertLessEqual(len(doc["metadata"]["name"]), 63)

    def test_invalid_role_configuration_fails_rendering(self):
        for setting in ["split.worker.replicaCount=-1", "split.worker.terminationGracePeriodSeconds=1", "split.worker.autoscaling.minReplicas=20,split.worker.autoscaling.maxReplicas=10,split.worker.autoscaling.enabled=true", "split.api.unknown=true"]:
            with self.subTest(setting=setting), self.assertRaises(subprocess.CalledProcessError):
                helm("--set", "split.enabled=true", "--set", setting)

    def test_kustomize_split_routes_only_to_api(self):
        rendered = subprocess.check_output(["kubectl", "kustomize", "deploy/kubernetes/overlays/split"], cwd=ROOT, text=True)
        check_split(self, [doc for doc in yaml.safe_load_all(rendered) if doc])

    def test_removed_config_sync_topic_is_not_injected(self):
        docs = helm()
        config = next(doc for doc in docs if doc["kind"] == "ConfigMap")
        self.assertNotIn("ASTER__CONFIG_SYNC__TOPIC", config["data"])
        for workload in (doc for doc in docs if doc["kind"] == "StatefulSet"):
            container = workload["spec"]["template"]["spec"]["containers"][0]
            names = {entry["name"] for entry in container["env"]}
            self.assertNotIn("ASTER__CONFIG_SYNC__TOPIC", names)
        with self.assertRaises(subprocess.CalledProcessError):
            helm("--set", "config.configSyncTopic=aster_drive.config_reload")
        rendered = subprocess.check_output(["kubectl", "kustomize", "deploy/kubernetes"], cwd=ROOT, text=True)
        self.assertNotIn("ASTER__CONFIG_SYNC__TOPIC", rendered)


if __name__ == "__main__":
    unittest.main()
