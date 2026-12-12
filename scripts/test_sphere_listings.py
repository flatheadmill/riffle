from fractions import Fraction
import hashlib
import json
from pathlib import Path
import random
import struct
import tempfile
import unittest
from check_sphere_listings import (
    check, check_with_limits, exit_status, work_preflight, check_cell, check_frame, check_interiors, check_outside_state, check_partition, frame,
    interval, gaps, nominal_bounds, complement_ids, face_boxes,
    strictly_separated, owner_bounds, check_owner_margin, OWNER_MARGIN,
)


def bits(values):
    return [struct.pack('>d', value).hex() for value in values]


def face_record(face, inside=False):
    center = [0.0, 0.0, 0.0]
    center[face % 3] = 1.0 if face < 3 else -1.0
    return {
        'cell_id': f'{((2 * face + 1) << 60):016x}', 'face': face, 'level': 0,
        'center_bits': bits(center),
        'bounds_bits': {'nominal': bits((-1.0, 1.0, -1.0, 1.0))},
        'complete_center_inside': inside,
    }


class ComplementControls(unittest.TestCase):
    def test_partition_rejects_missing_nested_and_duplicate_cells(self):
        faces = [face_record(face) for face in range(6)]
        check_partition(faces[:2], faces[2:])
        with self.assertRaises(AssertionError):
            check_partition(faces[:2], faces[3:])
        with self.assertRaises(AssertionError):
            check_partition(faces, [faces[0]])
        with self.assertRaises(AssertionError):
            check_partition(faces, [{'cell_id': '0400000000000000'}])

    def test_centres_must_be_strictly_inside_actual_bounds(self):
        for face in range(6):
            record = face_record(face)
            check_cell(record)
            record['center_bits'] = bits((1.0, 1.0, 1.0))
            with self.assertRaisesRegex(AssertionError, 'strictly inside'):
                check_cell(record)

    def test_nominal_bounds_decode_face_orientation(self):
        self.assertEqual(nominal_bounds('0400000000000000'), (-1, 0, -1, 0))
        self.assertEqual(nominal_bounds('0c00000000000000'), (-1, 0, 0, 1))
        self.assertEqual(nominal_bounds('2c00000000000000'), (0, 1, -1, 0))
        record = face_record(0)
        record['bounds_bits']['nominal'] = bits((-0.5, 1.0, -1.0, 1.0))
        with self.assertRaisesRegex(AssertionError, 'nominal bounds mismatch'):
            check_cell(record)

    def test_interior_verdict_requires_boundary_coverage(self):
        key = ('control', 0)
        members = {key: {'closed': True, 'source_line': 1}}
        listed = {key: [face_record(face) for face in range(1, 6)]}
        omitted = {key: [face_record(0, inside=True)]}
        report = check_interiors(members, listed, omitted, [])
        self.assertFalse(report['pass'])
        self.assertEqual(len(report['inside_omitted_cells']), 1)
        report = check_interiors(members, listed, omitted, [
            {'collection': 'control', 'member': 0},
        ])
        self.assertIsNone(report['pass'])
        self.assertEqual(report['inside_omitted_cells'], [])
        self.assertEqual(len(report['members_blocked_by_boundary_gaps']), 1)
        omitted[key][0]['complete_center_inside'] = False
        self.assertTrue(check_interiors(members, listed, omitted, [])['pass'])


class OwnerMarginControls(unittest.TestCase):
    def test_edge_complement_partitions_all_faces(self):
        faces = [face_record(face)['cell_id'] for face in range(6)]
        self.assertEqual(list(complement_ids([])), faces)
        self.assertEqual(list(complement_ids(faces)), [])
        leaf = '0000000000000001'
        omitted = list(complement_ids([leaf]))
        self.assertEqual(len(omitted), 95)
        check_partition([{'cell_id': leaf}], [{'cell_id': c} for c in omitted])
        with self.assertRaises(AssertionError):
            list(complement_ids([faces[0], leaf]))

    def test_exact_prefilters_never_hide_an_interval(self):
        rng = random.Random(7125)
        kinds = set()
        for _ in range(80):
            a, b = [tuple(Fraction(rng.randrange(-2, 3)) for _ in range(3))
                    for _ in range(2)]
            try:
                interval(a, b, 0, (-1, 1, -1, 1))
            except ValueError:
                continue
            for face, (kind, box) in enumerate(face_boxes(a, b)):
                kinds.add(kind)
                for bounds in [(-1, 1, -1, 1), (-1, 0, -1, 0),
                               (Fraction(1, 8), Fraction(1, 4), 0, Fraction(1, 2))]:
                    if kind == 'away' or (kind == 'box' and strictly_separated(box, bounds)):
                        self.assertIsNone(interval(a, b, face, bounds))
        self.assertEqual(kinds, {'away', 'box', 'mixed'})
        self.assertFalse(strictly_separated((0, 1, 0, 1), (1, 2, 0, 1)))
        self.assertEqual(owner_bounds(face_record(0)['cell_id']),
                         (-1 - OWNER_MARGIN, 1 + OWNER_MARGIN,
                          -1 - OWNER_MARGIN, 1 + OWNER_MARGIN))

    def test_margin_finds_a_gap_that_nominal_coverage_does_not(self):
        key = ('control', 0, 0)
        members = {key[:2]: {'source_line': 1, 'closed': False}}
        point = (Fraction(1), Fraction(1) - OWNER_MARGIN / 2, Fraction(0))
        edges = {key: {'a': point, 'b': point,
                       'occurrences': [{'cell_id': face_record(0)['cell_id']}]}}
        self.assertEqual(interval(point, point, 0, (-1, 1, -1, 1)), (0, 1))
        self.assertIsNone(interval(point, point, 1, (-1, 1, -1, 1)))
        report = check_owner_margin(edges, members)
        self.assertFalse(report['geometric_listing_margin_pass'])
        self.assertEqual(report['failed_edges'], 1)
        self.assertEqual(report['complement_partitions_checked'], 1)
        self.assertEqual(report['complement_cells_validated'], 5)
        self.assertEqual(report['open_member_failed_edges'], 1)
        self.assertEqual(report['first_failure_per_edge'][0]['face'], 1)
        edges[key]['occurrences'].append({'cell_id': face_record(1)['cell_id']})
        self.assertTrue(check_owner_margin(edges, members)['geometric_listing_margin_pass'])


class ReportControls(unittest.TestCase):
    def test_closed_member_must_agree_with_regional_outside_state(self):
        member = {'collection': 'control', 'member': 0, 'source_line': 1,
                  'closed': True, 'contains_hilbert_start': False}
        check_outside_state(member)
        member['contains_hilbert_start'] = True
        with self.assertRaisesRegex(AssertionError, 'initial state differs'):
            check_outside_state(member)

    def test_frame_sign_is_not_determined_by_quotients(self):
        p = (1.0, 0.5, 0.25)
        for face in range(6):
            u, v, w = frame(face, p)
            sample = {'face': face, 'preferred_face': 0,
                      'xyz_bits': bits(p), 'uv_bits': bits((u / w, v / w))}
            self.assertEqual(check_frame(sample), face == 0)
            if face == 3:
                sample['preferred_face'] = 3
                with self.assertRaisesRegex(AssertionError, 'positive w'):
                    check_frame(sample)

    def test_nominal_gap_fails_even_when_padding_covers_it(self):
        a, b = (1.0, 0.0, 0.25), (1.0, 1.0, 0.25)
        member = {
            'collection': 'control', 'member': 0, 'value_head': 0,
            'closed': False, 'source_line': 1,
            'edges': [{'index': 0, 'a_bits': bits(a), 'b_bits': bits(b)}],
            'frame_checks': [
                {'face': 0, 'preferred_face': 0, 'xyz_bits': bits(p),
                 'uv_bits': bits((p[1], p[2]))} for p in (a, b)
            ],
        }
        listings = []
        for cell, nominal in [('first', (0.0, 0.25, 0.0, 0.5)),
                              ('last', (0.75, 1.0, 0.0, 0.5))]:
            listings.append({
                'collection': 'control', 'member': 0, 'cell_id': cell, 'face': 0,
                'contains_center': False, 'complete_center_inside': False,
                'edge_indices': [0],
                'bounds_bits': {'nominal': bits(nominal),
                                'padded': bits((0.0, 1.0, 0.0, 0.5)),
                                'support': bits((0.0, 1.0, 0.0, 0.5))},
            })
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            manifest = {'version': 2, 'identity': 'synthetic control',
                        'members': 1, 'listings': 2}
            for name, records in [('members', [member]), ('listings', listings)]:
                data = ''.join(json.dumps(record) + '\n' for record in records).encode()
                (directory / f'{name}.jsonl').write_bytes(data)
                manifest[f'{name}_sha256'] = hashlib.sha256(data).hexdigest()
            (directory / 'manifest.json').write_text(json.dumps(manifest))
            report = check(directory)
        self.assertTrue(report['padded_coverage_and_extended_support_pass'])
        self.assertFalse(report['nominal_coverage_pass'])
        self.assertFalse(report['pass'])
        self.assertEqual(report['nominal_interior_status'],
                         'not run: export version 2 has no omitted-cell data')
        self.assertEqual(report['frame_sign_checks'], 2)
        self.assertEqual(report['edge_listing_counts'], {
            'histogram': {2: 1}, 'multi_listing_edges': 1,
            'maximum_listings_per_edge': 2,
        })


class WorkLimitControls(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        p = (1.0, 0.0, 0.0)
        self.member = {'collection':'control', 'member':0, 'value_head':0, 'source_line':1,
                       'closed':False, 'contains_hilbert_start':False,
                       'edges':[{'index':0, 'a_bits':bits(p), 'b_bits':bits(p)}],
                       'frame_checks':[{'face':0, 'preferred_face':0, 'xyz_bits':bits(p), 'uv_bits':bits((0.0,0.0))}]*2}
        self.listing = {**face_record(0), 'collection':'control', 'member':0,
                        'source_line':1, 'contains_center':False, 'edge_indices':[0]}
        for padding in ['padded','support']:
            self.listing['bounds_bits'][padding] = bits((-1.0,1.0,-1.0,1.0))
        self.write()

    def write(self):
        manifest = {'version':3, 'identity':'synthetic work control', 'members':1, 'listings':1,
                    'omitted_cells':0, 'nominal_face_bounds_bits':[bits((-1.,1.,-1.,1.))]*6}
        for name, rows in [('members',[self.member]), ('listings',[self.listing]), ('omitted',[])]:
            data = ''.join(json.dumps(row)+'\n' for row in rows).encode()
            (self.directory/f'{name}.jsonl').write_bytes(data)
            manifest[f'{name}_sha256'] = hashlib.sha256(data).hexdigest()
        (self.directory/'manifest.json').write_text(json.dumps(manifest))

    def test_limits_equal_to_complete_counts_pass(self):
        report = check_with_limits(self.directory, True, 1, 1, 5)
        self.assertTrue(report['pass'])
        self.assertEqual(exit_status(report), 0)
        self.assertEqual(report['work_preflight']['owner_complement_cells']['count'], 5)

    def test_record_or_occurrence_limit_leaves_ordinary_unresolved(self):
        for limits, stage in [((0,1,5),'bound records'), ((1,0,5),'edge occurrences')]:
            report = check_with_limits(self.directory, True, *limits)
            self.assertIsNone(report['pass'])
            self.assertIsNone(report['ordinary_checks_pass'])
            self.assertEqual(exit_status(report), 2)
            self.assertEqual(report['work_preflight']['stopped_stage'], stage)

    def test_complete_inventory_limit_covers_unlisted_edge_memory(self):
        report = check_with_limits(self.directory, True, 1, 1, 5, 0)
        self.assertIsNone(report['pass'])
        self.assertEqual(report['work_preflight']['stopped_stage'], 'complete edge inventory')
        self.assertEqual(report['work_preflight']['complete_edges']['count'], 1)
        self.assertFalse(report['work_preflight']['complete_edges']['complete'])
        self.assertEqual(exit_status(report), 2)

    def test_owner_budget_preserves_ordinary_evidence(self):
        report = check_with_limits(self.directory, True, 1, 1, 4)
        self.assertTrue(report['ordinary_checks_pass'])
        self.assertIsNone(report['pass'])
        self.assertEqual(exit_status(report), 2)
        counter = report['work_preflight']['owner_complement_cells']
        self.assertFalse(counter['complete'])
        self.assertEqual(counter['basis'], 'lower bound')
        self.assertEqual(counter['count'], 5)
        self.assertEqual(counter['stopped_at']['edge'], 0)

    def test_ordinary_failure_is_not_hidden_by_unrun_owner_margin(self):
        self.listing['contains_center'] = True
        self.write()
        report = check_with_limits(self.directory, True, 1, 1, 4)
        self.assertFalse(report['ordinary_checks_pass'])
        self.assertFalse(report['pass'])
        self.assertEqual(exit_status(report), 1)

    def test_bad_hash_is_not_a_budget_result(self):
        (self.directory/'listings.jsonl').write_text('{}\n')
        with self.assertRaisesRegex(AssertionError, 'hash mismatch'):
            check_with_limits(self.directory, True, 1, 1, 5)

    def test_unlisted_edges_are_counted_in_owner_work(self):
        self.member['edges'].append({**self.member['edges'][0], 'index':1})
        self.write()
        preflight = work_preflight(self.directory, 1, 1, 11, True)
        self.assertEqual(preflight['owner_complement_cells']['count'], 11)


class IntervalControls(unittest.TestCase):
    def test_cross_face_partition(self):
        a,b=(1,.5,.25),(.5,1,.25)
        first=interval(a,b,0,(-1,1,-1,1))
        second=interval(a,b,1,(-1,1,-1,1))
        self.assertEqual(first,(Fraction(0),Fraction(1,2)))
        self.assertEqual(second,(Fraction(1,2),Fraction(1)))
        self.assertEqual(gaps([first,second]),[])

    def test_endpoints_do_not_prove_portion_coverage(self):
        a,b=(1,0,.25),(1,1,.25)
        first=interval(a,b,0,(0,.25,0,.5))
        last=interval(a,b,0,(.75,1,0,.5))
        self.assertEqual(gaps([first,last]),[(Fraction(1,4),Fraction(3,4))])
        self.assertEqual(gaps([first,interval(a,b,0,(.25,.75,0,.5)),last]),[])

    def test_unsupported_and_touching_listings(self):
        a,b=(1,0,.25),(1,1,.25)
        self.assertIsNone(interval(a,b,0,(-1,-.5,0,.5)))
        self.assertEqual(interval(a,b,0,(.5,.5,.25,.25)),(Fraction(1,2),Fraction(1,2)))

    def test_points_and_opposite_directions(self):
        p=(1,.5,.25)
        self.assertEqual(interval(p,p,0,(-1,1,-1,1)),(Fraction(0),Fraction(1)))
        self.assertIsNone(interval(p,p,3,(-1,1,-1,1)))
        with self.assertRaises(ValueError):
            interval(p,tuple(-x for x in p),0,(-1,1,-1,1))

    def test_padding_overlap(self):
        a,b=(1,.5,.25),(.5,1,.25)
        limit=1+2**-40
        first=interval(a,b,0,(-limit,limit,-limit,limit))
        second=interval(a,b,1,(-limit,limit,-limit,limit))
        self.assertGreater(first[1],second[0])
        self.assertEqual(gaps([first,second]),[])


if __name__ == '__main__':
    unittest.main()
