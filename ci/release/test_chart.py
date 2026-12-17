"""Deployment and client trust contracts for the packaged Helm chart."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

CHART = Path(__file__).resolve().parents[2] / "charts/flame"


def render(*args):
    manifest = subprocess.check_output(["helm", "template", "flame", str(CHART), *args], text=True)
    return {obj["kind"]: obj for obj in yaml.safe_load_all(manifest) if obj}


@unittest.skipUnless(shutil.which("helm"), "requires helm")
class ChartTest(unittest.TestCase):
    def test_controller_defaults_and_node_endpoints_are_rendered_separately(self):
        driver = {"endpoint": "tcp://controller:10000", "parameters": {
            "server": "10.0.0.20", "share": "/exports/flame", "mountPermissions": "0770",
        }}
        values = {"cluster": {"volumes": {"nfs": driver}, "executors": {
            "volumes": {"nfs": "unix:///run/csi/worker.sock"},
        }}, "objectCache": {"volumes": {"nfs": "unix:///run/csi/cache.sock"}}}
        with tempfile.NamedTemporaryFile(mode="w", suffix=".yaml") as configuration:
            yaml.safe_dump(values, configuration)
            configuration.flush()
            objects = render("-f", configuration.name)
        config = yaml.safe_load(objects["ConfigMap"]["data"]["flame-cluster.yaml"])
        self.assertEqual(config["cluster"]["volumes"]["nfs"], driver)
        self.assertEqual(config["cluster"]["executors"]["volumes"]["nfs"], "unix:///run/csi/worker.sock")
        self.assertEqual(config["cache"]["volumes"]["nfs"], "unix:///run/csi/cache.sock")

    def test_controller_endpoint_shorthand_is_rejected(self):
        result = subprocess.run(
            ["helm", "template", "flame", str(CHART), "--set", "cluster.volumes.nfs=tcp://controller:10000"],
            check=False, capture_output=True, text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nfs", result.stderr)
        self.assertIn("object", result.stderr)

    def test_single_session_manager_and_plaintext_hook(self):
        objects = render()
        deployment = objects["Deployment"]["spec"]
        self.assertEqual(deployment["replicas"], 1)
        self.assertEqual(deployment["strategy"]["type"], "Recreate")
        self.assertEqual([v["name"] for v in objects["Pod"]["spec"]["volumes"]], ["client-config"])

    def test_hook_mounts_only_configured_ca_keys(self):
        objects = render(
            "--set", "tls.enabled=true,tls.mountPath=/custom",
            "--set", "tls.cluster.secretName=frontend,tls.cluster.caKey=frontend.pem",
            "--set", "tls.cache.secretName=objects,tls.cache.caKey=objects.pem",
        )
        client = yaml.safe_load(objects["ConfigMap"]["data"]["flame.yaml"])["contexts"][0]
        pod = objects["Pod"]["spec"]
        mounts = {m["name"]: m for m in pod["containers"][0]["volumeMounts"]}
        volume = next(v for v in pod["volumes"] if v["name"] == "client-ca")
        mount = mounts["client-ca"]
        self.assertTrue(mount["readOnly"])
        sources = volume["projected"]["sources"]
        self.assertEqual(len(sources), 2)
        for section, name in [("cluster", "frontend"), ("cache", "objects")]:
            ca_path = Path(client[section]["tls"]["ca_file"]).relative_to(mount["mountPath"])
            item = {"key": f"{name}.pem", "path": str(ca_path)}
            self.assertIn({"secret": {"name": name, "items": [item]}}, sources)
