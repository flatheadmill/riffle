"""Check one closed member while retaining only its edge-bearing listings."""
import argparse
from collections import Counter
import hashlib
import heapq
import json
from pathlib import Path

import check_sphere_listings as exact


class WorkLimit(Exception):
    pass


def digest(path):
    with path.open('rb') as source:
        return hashlib.file_digest(source, 'sha256').hexdigest()


def checked_rows(directory, name, manifest):
    count = 0
    previous = None
    checksum = hashlib.sha256()
    with (directory / f'{name}.jsonl').open('rb') as source:
        for line in source:
            checksum.update(line)
            record = json.loads(line)
            low, high = exact.cell_range(record['cell_id'])
            assert previous is None or previous < low, ('unordered or overlapping stream', name)
            previous = high
            count += 1
            yield low, high, name, record
    expected = manifest['listings' if name == 'listings' else 'omitted_cells']
    assert count == expected, (name, 'row count differs')
    assert checksum.hexdigest() == manifest[f'{name}_sha256'], (name, 'hash differs')


def stream_partition(directory, manifest, member, limits, work):
    rows = heapq.merge(checked_rows(directory, 'listings', manifest),
                      checked_rows(directory, 'omitted', manifest), key=lambda row: row[0])
    key = member['collection'], member['member'], member['source_line']
    retained = []
    mismatch = []
    outside = []
    inside_omitted = []
    counts = Counter()
    previous = -1
    for low, high, name, record in rows:
        assert low == previous + 2, ('partition gap or overlap', record['cell_id'])
        previous = high
        assert tuple(record[k] for k in ('collection', 'member', 'source_line')) == key
        exact.check_cell(record)
        assert type(record['complete_center_inside']) is bool
        counts['bound_records_checked'] += 1
        counts[name] += 1
        work['streamed_records'] = counts['bound_records_checked']
        detail = {k: record[k] for k in ('collection', 'member', 'source_line', 'cell_id')}
        if name == 'omitted':
            if record['complete_center_inside']:
                counts['inside_omitted_cells'] += 1
                if len(inside_omitted) < 50:
                    inside_omitted.append(detail)
            continue
        assert type(record['contains_center']) is bool
        assert isinstance(record['edge_indices'], list)
        assert len(set(record['edge_indices'])) == len(record['edge_indices'])
        if record['contains_center'] != record['complete_center_inside']:
            counts['center_state_mismatches'] += 1
            if len(mismatch) < 50:
                mismatch.append({**detail, 'stored': record['contains_center'],
                                 'complete': record['complete_center_inside']})
        if record['edge_indices']:
            work['retained_records'] += 1
            work['edge_occurrences'] += len(record['edge_indices'])
            if work['retained_records'] > limits['retained_records']:
                raise WorkLimit('retained edge-bearing records')
            if work['edge_occurrences'] > limits['edge_occurrences']:
                raise WorkLimit('edge occurrences')
            retained.append(record)
        else:
            counts['edge_free_listings'] += 1
            if not record['complete_center_inside']:
                counts['outside_edge_free_centers'] += 1
                if len(outside) < 50:
                    outside.append({'collection': key[0], 'value_head': member['value_head'],
                                    'cell_id': record['cell_id']})
    assert previous == (6 << 61) - 1, 'partition does not end at the sixth face'
    work.update(input_hashes_verified=True, partition_pass=True, stream_complete=True)
    return retained, counts, mismatch, outside, inside_omitted


def boundary_check(member, retained):
    key = member['collection'], member['member']
    edges = {}
    for raw in member['edges']:
        edge_key = (*key, raw['index'])
        assert edge_key not in edges
        edges[edge_key] = {'a': exact.point(raw['a_bits']), 'b': exact.point(raw['b_bits']),
                          'intervals': {p: [] for p in ('nominal', 'padded', 'support')},
                          'occurrences': []}
    unsupported_edges = dict.fromkeys(('nominal', 'padded', 'support'), 0)
    unsupported_values = {p: [] for p in unsupported_edges}
    for listing in retained:
        supported = dict.fromkeys(unsupported_edges, listing['complete_center_inside'])
        for index in listing['edge_indices']:
            edge_key = (*key, index)
            assert edge_key in edges, ('edge outside complete inventory', index)
            edge = edges[edge_key]
            occurrence = {'cell_id': listing['cell_id'], 'face': listing['face']}
            for padding in supported:
                part = exact.interval(edge['a'], edge['b'], listing['face'],
                                      exact.point(listing['bounds_bits'][padding]))
                occurrence[padding] = part
                if part is None:
                    unsupported_edges[padding] += 1
                else:
                    edge['intervals'][padding].append(part)
                    supported[padding] = True
            edge['occurrences'].append(occurrence)
        for padding, supported_here in supported.items():
            if not supported_here:
                unsupported_values[padding].append({'collection': key[0], 'value_head': member['value_head'],
                                                    'cell_id': listing['cell_id']})
    coverage = {p: [] for p in unsupported_edges}
    missing = []
    for edge_key, edge in edges.items():
        detail = {'collection': key[0], 'member': key[1], 'edge': edge_key[2],
                  'source_line': member['source_line']}
        if not edge['occurrences']:
            missing.append(detail)
        for padding in coverage:
            for low, high in exact.gaps(edge['intervals'][padding]):
                coverage[padding].append({**detail, **exact.gap_size(edge['a'], edge['b'], low, high)})
    return edges, coverage, missing, unsupported_edges, unsupported_values


def check(directory, max_retained_records=1_000_000, max_complete_edges=1_000_000,
          max_edge_occurrences=1_000_000, max_owner_cells=10_000_000):
    limits = {'retained_records': max_retained_records, 'complete_edges': max_complete_edges,
              'edge_occurrences': max_edge_occurrences, 'owner_complement_cells': max_owner_cells}
    assert all(type(v) is int and v >= 0 for v in limits.values())
    manifest_path = directory / 'manifest.json'
    manifest = json.loads(manifest_path.read_text())
    assert manifest['version'] >= 3 and manifest['members'] == 1, 'requires one member in a version 3 export'
    assert digest(directory / 'members.jsonl') == manifest['members_sha256']
    with (directory / 'members.jsonl').open() as source:
        member = json.loads(next(source))
        assert next(source, None) is None
    assert member['closed'] is True, 'requires a closed member'
    exact.check_outside_state(member)
    roots = manifest['nominal_face_bounds_bits']
    assert len(roots) == 6 and all(exact.point(b) == (-1, 1, -1, 1) for b in roots)
    assert all('preferred_face' in sample for sample in member['frame_checks'])
    frame_sign_checks = sum(exact.check_frame(sample) for sample in member['frame_checks'])
    assert frame_sign_checks == 2
    work = {'limits': limits, 'complete_edges': len(member['edges']), 'retained_records': 0,
            'edge_occurrences': 0, 'streamed_records': 0, 'input_hashes_verified': False,
            'partition_pass': None, 'stream_complete': False}
    base = {'scope': manifest['identity'], 'input_manifest_sha256': digest(manifest_path),
            'instrument': 'single-closed-member streaming partition and exact edge-bearing listing checks',
            'limitations': 'Selected member only. Complete parity shares the engine crossing primitive. Not merge provenance or a universal numerical proof. The original all-records cap result remains unchanged.',
            'integrity_order': 'Record checks run while hashing; a completed verdict is written only after both stream hashes and counts match.',
            'diagnostic_sampling': 'Centre mismatches and inside omitted cells retain the first 50. Unsupported value listings include all retained edge-bearing failures and the first 50 outside edge-free centres; separate counts remain exact.',
            'work': work, 'ordinary_checks_pass': None, 'owner_margin': None, 'pass': None}
    try:
        if work['complete_edges'] > max_complete_edges:
            raise WorkLimit('complete edge inventory')
        retained, counts, mismatched, outside, inside_omitted = stream_partition(directory, manifest, member, limits, work)
    except WorkLimit as stop:
        return {**base, 'status': 'not completed: work budget', 'stopped_stage': str(stop),
                'count_basis': 'stopped counts are lower bounds unless stream_complete is true'}
    edges, coverage, missing, unsupported_edges, unsupported_values = boundary_check(member, retained)
    unsupported_counts = {}
    for padding in unsupported_values:
        unsupported_counts[padding] = len(unsupported_values[padding]) + counts['outside_edge_free_centers']
        unsupported_values[padding].extend(outside)
        unsupported_values[padding].sort(key=lambda row: row['cell_id'])
    nominal_pass = not coverage['nominal']
    support_pass = not coverage['padded'] and not unsupported_counts['support'] and not counts['center_state_mismatches']
    interior_pass = not counts['inside_omitted_cells'] if nominal_pass else None
    interior = {'scope': 'nominal closed-cell interior coverage, gated by member boundary coverage; not floating-point owner-cell discovery',
                'checked_closed_members': int(nominal_pass),
                'passed_closed_members': int(interior_pass is True),
                'failed_closed_members': int(interior_pass is False),
                'blocked_closed_members': int(not nominal_pass),
                'omitted_cells': counts['omitted'],
                'members_blocked_by_boundary_gaps': [] if nominal_pass else [{'collection': member['collection'], 'member': member['member']}],
                'inside_omitted_cells': inside_omitted if nominal_pass else [], 'pass': interior_pass}
    ordinary = support_pass and nominal_pass and interior_pass is True
    owner_cells = 0
    owner_complete = True
    for edge in edges.values():
        for _ in exact.complement_ids([o['cell_id'] for o in edge['occurrences']]):
            owner_cells += 1
            if owner_cells > max_owner_cells:
                owner_complete = False
                break
        if not owner_complete:
            break
    work['owner_complement_cells'] = {'count': owner_cells, 'complete': owner_complete,
                                      'basis': 'exact count' if owner_complete else 'lower bound'}
    if owner_complete:
        margin = exact.check_owner_margin(edges, {(member['collection'], member['member']): member})
        assert margin['complement_cells_validated'] == owner_cells
        margin['candidate_discovery_pass'] = ordinary and margin['geometric_listing_margin_pass']
        verdict = ordinary and margin['geometric_listing_margin_pass']
    else:
        margin = {'status': 'not run: complement work budget', 'geometric_listing_margin_pass': None,
                  'candidate_discovery_pass': None}
        verdict = None if ordinary else False
    histogram = Counter(len(e['occurrences']) for e in edges.values())
    return {**base, 'status': 'passed' if verdict is True else ('failed' if verdict is False else 'not completed: work budget'),
            'members': 1, 'edges': len(edges), 'listings_read': counts['listings'],
            'frame_checks': len(member['frame_checks']), 'frame_sign_checks': frame_sign_checks,
            'nominal_bound_checks': counts['bound_records_checked'], 'stream_counts': dict(counts),
            'edge_listing_counts': {'histogram': dict(sorted(histogram.items())),
                                   'multi_listing_edges': sum(n for count, n in histogram.items() if count > 1),
                                   'maximum_listings_per_edge': max(histogram, default=0)},
            'edges_without_listings': missing, 'coverage_gaps': coverage,
            'unsupported_edge_occurrences': unsupported_edges, 'unsupported_value_listings': unsupported_values,
            'unsupported_value_listing_counts': unsupported_counts,
            'center_state_mismatches': mismatched, 'center_state_mismatch_count': counts['center_state_mismatches'],
            'diagnostic_samples_truncated': any(counts[k] > 50 for k in ('center_state_mismatches', 'outside_edge_free_centers', 'inside_omitted_cells')),
            'nominal_interior': interior, 'nominal_interior_status': 'blocked: some members failed nominal boundary coverage' if interior_pass is None else ('passed' if interior_pass else 'failed'),
            'padded_coverage_and_extended_support_pass': support_pass,
            'nominal_coverage_pass': nominal_pass, 'ordinary_checks_pass': ordinary,
            'owner_margin': margin, 'pass': verdict}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('export', type=Path)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--max-retained-records', type=int, default=1_000_000)
    parser.add_argument('--max-complete-edges', type=int, default=1_000_000)
    parser.add_argument('--max-edge-occurrences', type=int, default=1_000_000)
    parser.add_argument('--max-owner-complement-cells', type=int, default=10_000_000)
    args = parser.parse_args()
    report = check(args.export, args.max_retained_records, args.max_complete_edges,
                   args.max_edge_occurrences, args.max_owner_complement_cells)
    with args.out.open('x') as target:
        json.dump(report, target, indent=2)
        target.write('\n')
    print(json.dumps({k: report[k] for k in ('status', 'ordinary_checks_pass', 'pass')}))
    raise SystemExit(exact.exit_status(report))


if __name__ == '__main__':
    main()
