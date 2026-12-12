import copy
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import check_sphere_listings as original
import check_streamed_sphere_listing as streamed
from test_sphere_listings import bits, face_record

DIAGNOSTICS = ('members', 'edges', 'listings_read', 'frame_checks', 'frame_sign_checks',
               'nominal_bound_checks', 'edge_listing_counts', 'edges_without_listings',
               'coverage_gaps', 'unsupported_edge_occurrences', 'unsupported_value_listings',
               'center_state_mismatches', 'nominal_interior', 'nominal_interior_status',
               'padded_coverage_and_extended_support_pass', 'nominal_coverage_pass',
               'ordinary_checks_pass', 'owner_margin', 'pass')


class StreamingControls(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        a, b, c = (1., -.25, -.25), (1., .25, -.25), (1., 0., .25)
        self.member = {'collection': 'control', 'member': 0, 'value_head': 0, 'source_line': 1,
                       'closed': True, 'contains_hilbert_start': False, 'ring_offsets': [0, 4],
                       'vertex_count': 4,
                       'edges': [{'index': i, 'a_bits': bits(x), 'b_bits': bits(y)}
                                 for i, (x, y) in enumerate([(a, b), (b, c), (c, a)])],
                       'frame_checks': [{'face': 0, 'preferred_face': 0,
                                         'xyz_bits': bits(a), 'uv_bits': bits((-.25, -.25))}] * 2}
        self.listed = [self.record(0, True, [0, 1, 2])]
        self.omitted = [self.record(face) for face in range(1, 6)]

    def record(self, face, inside=False, edges=None):
        r = {**face_record(face, inside), 'collection': 'control', 'member': 0, 'source_line': 1}
        if edges is not None:
            r.update(contains_center=inside, edge_indices=edges)
            r['bounds_bits'].update(padded=bits((-1., 1., -1., 1.)), support=bits((-1., 1., -1., 1.)))
        return r

    def write(self, members=None):
        members = [self.member] if members is None else members
        manifest = {'version': 3, 'identity': 'synthetic streaming control', 'members': len(members),
                    'listings': len(self.listed), 'omitted_cells': len(self.omitted),
                    'nominal_face_bounds_bits': [bits((-1., 1., -1., 1.))] * 6}
        for name, rows in [('members', members), ('listings', self.listed), ('omitted', self.omitted)]:
            data = ''.join(json.dumps(r) + '\n' for r in rows).encode()
            (self.directory / f'{name}.jsonl').write_bytes(data)
            manifest[f'{name}_sha256'] = hashlib.sha256(data).hexdigest()
        (self.directory / 'manifest.json').write_text(json.dumps(manifest))

    def equivalent(self):
        self.write()
        before = original.check(self.directory, owner_margin=True)
        after = streamed.check(self.directory)
        for key in DIAGNOSTICS:
            self.assertEqual(after[key], before[key], key)
        return after

    def test_full_diagnostic_equality(self):
        self.assertTrue(self.equivalent()['pass'])

    def test_partition_catches_missing_duplicate_and_nested_cells(self):
        self.omitted.pop()
        self.write()
        with self.assertRaises(AssertionError):
            streamed.check(self.directory)
        self.omitted.append(self.record(5))
        self.omitted.insert(0, self.record(0))
        self.write()
        with self.assertRaises(AssertionError):
            streamed.check(self.directory)
        self.omitted[0]['cell_id'] = '0400000000000000'
        self.write()
        with self.assertRaises(AssertionError):
            streamed.check(self.directory)

    def test_each_stream_must_be_ordered(self):
        self.omitted.reverse()
        self.write()
        with self.assertRaises(AssertionError):
            streamed.check(self.directory)

    def test_bounds_and_centres_are_checked_on_omitted_and_listed_cells(self):
        for row in [self.listed[0], self.omitted[0]]:
            old = row['center_bits']
            row['center_bits'] = bits((1., 1., 1.))
            self.write()
            with self.assertRaisesRegex(AssertionError, 'strictly inside'):
                streamed.check(self.directory)
            row['center_bits'] = old
        self.listed[0]['bounds_bits']['nominal'] = bits((-.5, 1., -1., 1.))
        self.write()
        with self.assertRaisesRegex(AssertionError, 'nominal bounds mismatch'):
            streamed.check(self.directory)

    def test_missing_edge_and_wrong_stored_center_match_original_diagnostics(self):
        self.listed[0]['edge_indices'].pop()
        self.assertFalse(self.equivalent()['pass'])
        self.listed[0]['edge_indices'].append(2)
        self.listed[0]['contains_center'] = False
        self.assertFalse(self.equivalent()['pass'])

    def test_outside_edge_free_support_and_inside_omitted_are_not_ignored(self):
        self.listed.append(self.record(1, False, []))
        self.omitted.pop(0)
        self.assertFalse(self.equivalent()['pass'])
        self.listed.pop()
        self.omitted.insert(0, self.record(1, True))
        self.assertFalse(self.equivalent()['pass'])

    def test_limits_preserve_uncompleted_stages(self):
        self.write()
        for limits in [{'max_complete_edges': 2}, {'max_retained_records': 0}, {'max_edge_occurrences': 2}]:
            report = streamed.check(self.directory, **limits)
            self.assertIsNone(report['pass'])
            self.assertIsNone(report['ordinary_checks_pass'])
        report = streamed.check(self.directory, max_owner_cells=0)
        self.assertTrue(report['ordinary_checks_pass'])
        self.assertIsNone(report['pass'])
        self.listed[0]['contains_center'] = False
        self.write()
        self.assertFalse(streamed.check(self.directory, max_owner_cells=0)['pass'])

    def test_hash_error_never_becomes_a_verdict(self):
        self.write()
        with (self.directory / 'listings.jsonl').open('a') as target:
            target.write(' ')
        with self.assertRaises((AssertionError, json.JSONDecodeError)):
            streamed.check(self.directory)

    def test_open_and_multiple_members_are_refused(self):
        self.member['closed'] = False
        self.write()
        with self.assertRaisesRegex(AssertionError, 'closed member'):
            streamed.check(self.directory)
        self.member['closed'] = True
        self.write([self.member, copy.deepcopy(self.member)])
        with self.assertRaisesRegex(AssertionError, 'one member'):
            streamed.check(self.directory)


if __name__ == '__main__':
    unittest.main()
