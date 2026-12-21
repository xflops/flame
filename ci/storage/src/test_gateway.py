"""Rootless checks of the exact Envoy JSON used by real Docker acceptance."""

import json
import subprocess
import unittest
from pathlib import Path


def gateway_config(ports):
    return json.loads(subprocess.check_output([
        "bash", str(Path(__file__).resolve().parents[1] / "e2e.sh"),
        "gateway-config", *map(str, ports),
    ], stderr=subprocess.PIPE, text=True))


class GatewayConfigTest(unittest.TestCase):
    def test_tls_http2_affinity_and_no_retry_policy(self):
        config = json.loads(json.dumps(gateway_config([19091, 19092])))
        resources = config['static_resources']
        listener, plaintext = resources['listeners']
        self.assertEqual(plaintext['address']['socket_address'], {'address': '127.0.0.1', 'port_value': 19093})
        self.assertNotIn('transport_socket', plaintext['filter_chains'][0])
        self.assertEqual(plaintext['filter_chains'][0]['filters'], listener['filter_chains'][0]['filters'])
        self.assertEqual(listener['address']['socket_address']['port_value'], 19090)
        self.assertEqual(config['admin']['address']['socket_address']['port_value'], 19099)
        chain = listener['filter_chains'][0]
        downstream = chain['transport_socket']['typed_config']['common_tls_context']
        self.assertEqual(downstream['alpn_protocols'], ['h2'])
        self.assertEqual(downstream['tls_certificates'][0]['private_key']['filename'], '/etc/flame-certs/server.key')
        manager = chain['filters'][0]['typed_config']
        self.assertEqual(manager['codec_type'], 'HTTP2')
        route = manager['route_config']['virtual_hosts'][0]['routes'][0]['route']
        self.assertEqual(route['hash_policy'], [{'header': {'header_name': 'x-flame-volume'}}])
        self.assertEqual(route['timeout'], '0s')
        self.assertNotIn('retry_policy', route)
        cluster = resources['clusters'][0]
        self.assertEqual(cluster['name'], route['cluster'])
        self.assertEqual(cluster['lb_policy'], 'RING_HASH')
        self.assertEqual(cluster['ring_hash_lb_config']['minimum_ring_size'], 4096)
        self.assertEqual(cluster['ring_hash_lb_config']['maximum_ring_size'], 4096)
        self.assertIn('http2_protocol_options', cluster)
        validation = cluster['transport_socket']['typed_config']['common_tls_context']['validation_context']
        self.assertEqual(cluster['transport_socket']['typed_config']['common_tls_context']['alpn_protocols'], ['h2'])
        self.assertEqual(validation['trusted_ca']['filename'], '/etc/flame-certs/ca.crt')
        self.assertEqual(validation['match_typed_subject_alt_names'], [{
            'san_type': 'IP_ADDRESS', 'matcher': {'exact': '127.0.0.1'},
        }])
        self.assertEqual([e['endpoint']['address']['socket_address']['port_value'] for e in cluster['load_assignment']['endpoints'][0]['lb_endpoints']], [19091, 19092])

    def test_rebalance_config_contains_only_remaining_backend(self):
        cluster = gateway_config([19092])['static_resources']['clusters'][0]
        endpoints = cluster['load_assignment']['endpoints'][0]['lb_endpoints']
        self.assertEqual(len(endpoints), 1)
        self.assertEqual(endpoints[0]['endpoint']['address']['socket_address']['port_value'], 19092)

    def test_invalid_backend_sets_fail_before_start(self):
        for ports in ([], [19091, 19091], [0], [65536], [True], ['invalid']):
            with self.subTest(ports=ports), self.assertRaises(subprocess.CalledProcessError):
                gateway_config(ports)


if __name__ == '__main__':
    unittest.main()
