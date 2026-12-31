import unittest

from federation import config, percentile


class FederationBenchmarkContract(unittest.TestCase):
    def test_config_has_private_loopback_inbound_and_explicit_selected_outbound(self):
        document = config(12345, 10, 'zephyr', 'private-secret')
        inbound = document['inbounds'][0]
        self.assertEqual(inbound['listen'], '127.0.0.1')
        self.assertEqual(inbound['listen_port'], 12345)
        self.assertEqual(inbound['users'], [{'username': 'zephyr', 'password': 'private-secret'}])
        self.assertEqual(document['route']['final'], 'selected')
        self.assertEqual(document['outbounds'][-1]['outbounds'], ['node-0'])

    def test_zero_node_config_still_has_a_valid_direct_route(self):
        document = config(12345, 0, 'zephyr', 'private-secret')
        self.assertEqual(document['route']['final'], 'direct')
        self.assertEqual([row['tag'] for row in document['outbounds']], ['direct'])

    def test_percentile_uses_ceiling_rank_and_empty_values_are_missing(self):
        self.assertEqual(percentile([5, 1, 4, 2, 3], 50), 3)
        self.assertEqual(percentile([5, 1, 4, 2, 3], 95), 5)
        self.assertIsNone(percentile([], 95))


if __name__ == '__main__':
    unittest.main()
