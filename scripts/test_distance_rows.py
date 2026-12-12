#!/usr/bin/env python3
import copy
import json
import math
from pathlib import Path
import struct
import tempfile
import unittest

from reduce_distance_rows import reduce_manifest, sha256


def bits(value):
    return struct.pack('>d', value).hex()


def put(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def binding(path):
    return {'file':str(path), 'sha256':sha256(path)}


def value(ordinal, head, distance):
    return {'kind':'value', 'segment_id':'segment', 'source_line':ordinal, 'value_head':head,
            'squared_chord_bits':bits(distance), 'radians':None if math.isinf(distance) else 0.1,
            'special':'infinity' if math.isinf(distance) else None, 'route':'edge_minimum',
            'members':1, 'vertices':1, 'edges':1, 'origin_true_members':0}


class DistanceRows(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.plan = self.root / 'plan.json'
        self.out = self.root / 'out'
        self.manifest = {'version':1, 'scope':'calibration', 'geometry_sha256':'geometry', 'source_sha256':'source',
                         'source_ingest_sha256':'ingest', 'index_meta_sha256':'index',
                         'executable_sha256':'executable', 'query_manifest_sha256':'query-manifest'}
        inventory = self.root / 'inventory.txt'
        inventory.write_text('1\n2\n3\n4\n')
        self.manifest['inventory'] = {**binding(inventory), 'documents':4}
        thresholds = []
        for name, chord in [('primary', 0.25), ('secondary', 0.5)]:
            query = {'name':name, 'geometry_sha256':'geometry', 'radians_bits':bits(0.5),
                     'squared_chord_threshold_bits':bits(chord)}
            record = self.root / f'{name}.json'
            put(record, {'results':[{'query':query}]})
            thresholds.append({**query, 'rust_record':binding(record)})
        self.manifest['thresholds'] = thresholds
        self.manifest['shards'] = []
        self.rows = [[value(1, 11, 0.5), value(1, 10, 0.1),
                      {'kind':'no_geometry', 'segment_id':'segment', 'source_line':3, 'value_head':None}],
                     [value(4, 40, math.inf), value(2, 20, 0.3)]]
        self.reports = []
        for stripe, selected in enumerate([[1, 3], [2, 4]]):
            folder = self.root / f'shard-{stripe}'
            folder.mkdir()
            ordinals = folder / 'ordinals.json'
            put(ordinals, selected)
            exit_code = folder / 'exit.txt'
            exit_code.write_text('0\n')
            row_path = folder / 'rows.jsonl'
            row_path.write_text(''.join(json.dumps(row) + '\n' for row in self.rows[stripe]))
            ids = folder / 'primary.ids.json'
            put(ids, [1] if stripe == 0 else [])
            near = [self.rows[0][1], self.rows[0][0]] if stripe == 0 else [None, self.rows[1][1]]
            result = {'query':thresholds[0], 'distance_rows':{**binding(row_path), 'rows':len(self.rows[stripe]),
                       'value_rows':2, 'no_geometry_rows':1 if stripe == 0 else 0},
                      'complete_values':2, 'documents_without_geometry':1 if stripe == 0 else 0,
                      'origin_true_members':0, 'origin_true_source_lines':0,
                      'result_file':str(ids), 'result_sha256':sha256(ids), 'hits':1 if stripe == 0 else 0,
                      'nearest_value_below_or_at_threshold':near[0], 'nearest_value_above_threshold':near[1]}
            report = {key:self.manifest[key] for key in ['source_ingest_sha256', 'index_meta_sha256', 'query_manifest_sha256']}
            report.update({'population_documents':2, 'scope':'selected source ordinals',
                           'source_ingest':{'source_sha256':'source'}, 'executable':{'sha256':'executable'},
                           'ordinals_sha256':sha256(ordinals), 'segments':[{'id':'segment'}], 'results':[result]})
            report_path = folder / 'reference.json'
            put(report_path, report)
            self.reports.append(report)
            self.manifest['shards'].append({'ordinals':binding(ordinals), 'reference':str(report_path), 'exit_code':str(exit_code)})
        put(self.plan, self.manifest)

    def refresh(self, stripe=0):
        report = self.reports[stripe]
        metadata = report['results'][0]['distance_rows']
        path = Path(metadata['file'])
        path.write_text(''.join(json.dumps(row) + '\n' for row in self.rows[stripe]))
        metadata['sha256'] = sha256(path)
        put(Path(self.manifest['shards'][stripe]['reference']), report)

    def fail(self, message):
        with self.assertRaisesRegex(ValueError, message):
            reduce_manifest(self.plan, self.out)
        self.assertFalse((self.out / 'reduction.json').exists())

    def test_or_special_no_geometry_and_sorted_union(self):
        report = reduce_manifest(self.plan, self.out)
        self.assertEqual(report['counts']['documents'], 4)
        self.assertEqual(report['counts']['value_rows'], 4)
        self.assertEqual(report['counts']['no_geometry_rows'], 1)
        self.assertEqual((self.out / 'primary.ids.json').read_bytes(), b'[\n  1\n]\n')
        self.assertEqual((self.out / 'secondary.ids.json').read_bytes(), b'[\n  1,\n  2\n]\n')
        self.assertEqual(report['results'][0]['nearest_value_above_threshold']['squared_chord_bits'], bits(0.3))
        self.assertEqual(report['results'][1]['nearest_value_below_or_at_threshold']['squared_chord_bits'], bits(0.5))
        with self.assertRaises(FileExistsError):
            reduce_manifest(self.plan, self.out)

    def test_duplicate_value(self):
        self.rows[0].append(copy.deepcopy(self.rows[0][0]))
        self.refresh()
        self.fail('duplicate segment/value head')

    def test_missing_document(self):
        self.rows[0].pop()
        self.refresh()
        self.fail('missing document')

    def test_no_geometry_then_value(self):
        self.rows[0].append(value(3, 30, 0.1))
        self.refresh()
        self.fail('mixed document')

    def test_value_then_no_geometry(self):
        self.rows[0].append({'kind':'no_geometry', 'segment_id':'segment', 'source_line':1, 'value_head':None})
        self.refresh()
        self.fail('mixed or repeated')

    def test_outside_shard(self):
        self.rows[0][0]['source_line'] = 2
        self.refresh()
        self.fail('outside shard')

    def test_negative_and_nan_are_unresolved(self):
        for distance in [-1.0, -math.inf, math.nan]:
            self.rows[0][0]['squared_chord_bits'] = bits(distance)
            self.refresh()
            self.out = self.root / str(distance)
            self.fail('unresolved')

    def test_special_mismatch(self):
        self.rows[1][0]['special'] = None
        self.refresh(1)
        self.fail('special tag')

    def test_count_mismatch(self):
        self.reports[0]['results'][0]['distance_rows']['rows'] += 1
        self.refresh()
        self.fail('rows count')

    def test_hash_mismatch(self):
        Path(self.reports[0]['results'][0]['distance_rows']['file']).write_text('{}\n')
        self.fail('hash mismatch')

    def test_failed_process(self):
        Path(self.manifest['shards'][0]['exit_code']).write_text('1\n')
        self.fail('process did not succeed')

    def test_identity_mismatch(self):
        self.reports[0]['executable']['sha256'] = 'wrong'
        self.refresh()
        self.fail('executable differs')

    def test_incomplete_or_overlapping_stripes(self):
        path = Path(self.manifest['shards'][0]['ordinals']['file'])
        put(path, [1, 2])
        self.manifest['shards'][0]['ordinals'] = binding(path)
        put(self.plan, self.manifest)
        self.fail('inventory stripe')

    def test_threshold_not_from_rust(self):
        self.manifest['thresholds'][1]['squared_chord_threshold_bits'] = bits(math.nextafter(0.5, 1.0))
        put(self.plan, self.manifest)
        self.fail('differs from Rust')

    def test_threshold_geometry(self):
        self.manifest['thresholds'][1]['geometry_sha256'] = 'other'
        put(self.plan, self.manifest)
        self.fail('geometry differs')

    def test_primary_ids_byte_equality(self):
        result = self.reports[0]['results'][0]
        path = Path(result['result_file'])
        path.write_text('[1]\n')
        result['result_sha256'] = sha256(path)
        self.refresh()
        self.fail('byte for byte')

    def test_primary_neighbor(self):
        self.reports[0]['results'][0]['nearest_value_above_threshold'] = copy.deepcopy(self.rows[0][0])
        self.reports[0]['results'][0]['nearest_value_above_threshold']['squared_chord_bits'] = bits(0.4)
        self.refresh()
        self.fail('primary neighbor squared_chord_bits')

    def test_head_unique_across_shards(self):
        self.rows[1][0]['value_head'] = 10
        self.refresh(1)
        self.fail('across shards')

    def test_complete_population_count(self):
        self.manifest['scope'] = 'complete'
        put(self.plan, self.manifest)
        self.reports[0]['segments'][0]['live_docs'] = 5
        self.refresh()
        self.fail('complete inventory count')

    def test_neighbor_ties_do_not_depend_on_iteration_order(self):
        self.rows[0][0]['squared_chord_bits'] = bits(0.1)
        self.reports[0]['results'][0]['nearest_value_below_or_at_threshold'] = self.rows[0][0]
        self.reports[0]['results'][0]['nearest_value_above_threshold'] = None
        self.refresh()
        report = reduce_manifest(self.plan, self.out)
        self.assertEqual(report['results'][0]['nearest_value_below_or_at_threshold']['value_head'], 10)

    def test_inclusive_and_one_ulp_neighbors(self):
        self.rows[0][1]['squared_chord_bits'] = bits(0.25)
        self.rows[1][1]['squared_chord_bits'] = bits(math.nextafter(0.25, 1.0))
        self.rows[0][0]['squared_chord_bits'] = bits(math.nextafter(0.25, 0.0))
        self.reports[0]['results'][0]['nearest_value_above_threshold'] = None
        self.refresh()
        self.refresh(1)
        report = reduce_manifest(self.plan, self.out)
        self.assertEqual([entry['hits'] for entry in report['results']], [1, 2])
        self.assertEqual(report['results'][0]['nearest_value_below_or_at_threshold']['squared_chord_bits'], bits(0.25))


if __name__ == '__main__':
    unittest.main()
