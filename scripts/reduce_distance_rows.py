#!/usr/bin/env python3
"""Validate complete-value reference shards and derive exact-threshold ID files."""

import argparse
from array import array
from contextlib import ExitStack
import heapq
from collections import Counter
import hashlib
import json
import math
from pathlib import Path
import re
import struct


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open('rb') as source:
        for chunk in iter(lambda: source.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


def checked_file(base, record):
    path = base / record['file']
    require(sha256(path) == record['sha256'], f'hash mismatch: {path}')
    return path


def read_json(path):
    return json.loads(Path(path).read_text())


def write_json(path, value):
    with Path(path).open('x') as target:
        json.dump(value, target, indent=2)
        target.write('\n')


def number(bits):
    require(isinstance(bits, str) and re.fullmatch('[0-9a-f]{16}', bits), 'bad f64 bits')
    return struct.unpack('>d', bytes.fromhex(bits))[0]


def ids_bytes(ids):
    return (json.dumps(ids, indent=2) + '\n').encode()


def positive_integer(value):
    return type(value) is int and value > 0


def inventory_lines(path):
    previous = 0
    with path.open() as source:
        for line in source:
            value = int(line)
            require(value > previous, 'inventory must be positive, sorted and unique')
            previous = value
            yield value


def nearer(candidate, prior, inside):
    if prior is None:
        return True
    distance, row = candidate
    previous, previous_row = prior
    if distance != previous:
        return distance > previous if inside else distance < previous
    key = lambda value: (value['source_line'], value['segment_id'], value['value_head'])
    return key(row) < key(previous_row)


def reduce_shard(report_path, selected, thresholds, identity):
    report = read_json(report_path)
    for key in ['index_meta_sha256', 'query_manifest_sha256', 'source_ingest_sha256']:
        require(report[key] == identity[key], f'shard {key} differs')
    require(report['source_ingest']['source_sha256'] == identity['source_sha256'], 'source differs')
    require(report['executable']['sha256'] == identity['executable_sha256'], 'executable differs')
    require(report['population_documents'] == len(selected), 'population differs')
    require(report['scope'] == 'selected source ordinals', 'expected an explicitly selected shard')
    require(len(report['results']) == 1, 'exactly one reference query is required')
    result = report['results'][0]
    primary = thresholds[0]
    for key in ['name', 'geometry_sha256', 'radians_bits', 'squared_chord_threshold_bits']:
        require(result['query'][key] == primary[key], f'primary query {key} differs')
    metadata = result['distance_rows']
    require(isinstance(metadata, dict), 'missing per-value rows')
    rows_path = checked_file(report_path.parent, metadata)
    segments = {segment['id'] for segment in report['segments']}
    documents = {ordinal: None for ordinal in selected}
    keys = set()
    matches = [set() for _ in thresholds]
    neighbors = [[None, None] for _ in thresholds]
    primary_neighbors = [None, None]
    limits = [number(item['squared_chord_threshold_bits']) for item in thresholds]
    routes = Counter()
    counts = Counter(rows=0, value_rows=0, no_geometry_rows=0, origin_true_members=0)
    origin_lines = set()
    with rows_path.open() as rows:
        for line in rows:
            row = json.loads(line)
            counts['rows'] += 1
            ordinal = row['source_line']
            require(positive_integer(ordinal) and ordinal in documents, 'row outside shard')
            segment = row['segment_id']
            require(segment in segments, 'unknown segment')
            state = documents[ordinal]
            kind = row['kind']
            require(kind in ('value', 'no_geometry'), 'unknown row kind')
            if kind == 'no_geometry':
                require(state is None and row['value_head'] is None, 'mixed or repeated no_geometry')
                require('squared_chord_bits' not in row, 'distance on no_geometry row')
                documents[ordinal] = (segment, kind)
                counts['no_geometry_rows'] += 1
                continue
            require(state is None or state == (segment, kind), 'mixed document rows')
            documents[ordinal] = (segment, kind)
            head = row['value_head']
            require(type(head) is int and 0 <= head < 2**32, 'bad value head')
            key = (segment, head)
            require(key not in keys, 'duplicate segment/value head')
            keys.add(key)
            distance = number(row['squared_chord_bits'])
            require(not math.isnan(distance) and distance >= 0, 'unresolved negative or NaN distance')
            special = 'infinity' if math.isinf(distance) else None
            require(row['special'] == special, 'special tag differs from bits')
            require(distance <= 4 or special == 'infinity', 'squared chord exceeds four')
            require(row['route'] in ('edge_minimum', 'query_vertex_in_candidate', 'candidate_vertex_in_query'), 'unknown route')
            require(row['route'] == 'edge_minimum' or distance == 0, 'nonzero containment route')
            for field in ['members', 'vertices', 'edges', 'origin_true_members']:
                require(type(row[field]) is int and row[field] >= 0, f'bad {field} count')
            require(row['origin_true_members'] <= row['members'], 'too many origin true members')
            counts['value_rows'] += 1
            counts['origin_true_members'] += row['origin_true_members']
            if row['origin_true_members']:
                origin_lines.add(ordinal)
            routes[row['route']] += 1
            for index, limit in enumerate(limits):
                inside = distance <= limit
                if inside:
                    matches[index].add(ordinal)
                if not math.isfinite(distance):
                    continue
                side = 0 if inside else 1
                candidate = (distance, row)
                if nearer(candidate, neighbors[index][side], inside):
                    neighbors[index][side] = candidate
                if index == 0:
                    prior = primary_neighbors[side]
                    if prior is None or (distance > prior[0] if inside else distance < prior[0]):
                        primary_neighbors[side] = candidate
    require(all(state is not None for state in documents.values()), 'missing document rows')
    for key in ['rows', 'value_rows', 'no_geometry_rows']:
        require(counts[key] == metadata[key], f'{key} count differs')
    require(counts['value_rows'] == result['complete_values'], 'complete value count differs')
    require(counts['no_geometry_rows'] == result['documents_without_geometry'], 'empty count differs')
    require(counts['origin_true_members'] == result['origin_true_members'], 'origin member count differs')
    require(len(origin_lines) == result['origin_true_source_lines'], 'origin document count differs')
    ids_path = checked_file(report_path.parent, {'file': result['result_file'], 'sha256': result['result_sha256']})
    ordered = [sorted(group) for group in matches]
    require(len(ordered[0]) == result['hits'], 'primary hit count differs')
    require(ids_path.read_bytes() == ids_bytes(ordered[0]), 'primary ids differ byte for byte')
    for side, name in enumerate(['nearest_value_below_or_at_threshold', 'nearest_value_above_threshold']):
        computed = primary_neighbors[side]
        reported = result[name]
        require((computed is None) == (reported is None), 'primary neighbor presence differs')
        if computed is not None:
            for key in ['source_line', 'value_head', 'squared_chord_bits']:
                require(computed[1][key] == reported[key], f'primary neighbor {key} differs')
    return ordered, neighbors, dict(counts), dict(routes), sha256(report_path), keys


def reduce_manifest(manifest_path, out):
    manifest_path = Path(manifest_path)
    base = manifest_path.parent
    manifest = read_json(manifest_path)
    require(manifest['version'] == 1, 'unsupported manifest version')
    require(manifest['scope'] in ('calibration', 'complete'), 'unknown population scope')
    thresholds = manifest['thresholds']
    require(thresholds, 'missing thresholds')
    names = set()
    for threshold in thresholds:
        name = threshold['name']
        require(re.fullmatch('[a-zA-Z0-9_-]+', name) and name not in names, 'bad or repeated threshold name')
        names.add(name)
        require(threshold['geometry_sha256'] == manifest['geometry_sha256'], 'threshold geometry differs')
        radians = number(threshold['radians_bits'])
        limit = number(threshold['squared_chord_threshold_bits'])
        require(math.isfinite(radians) and 0 <= radians <= math.pi, 'invalid angular threshold')
        require(math.isfinite(limit) and 0 <= limit <= 4, 'invalid chord threshold')
        source = read_json(checked_file(base, threshold['rust_record']))
        records = [result['query'] for result in source['results'] if result['query']['name'] == name]
        require(len(records) == 1, 'threshold missing or ambiguous in Rust record')
        for key in ['name', 'geometry_sha256', 'radians_bits', 'squared_chord_threshold_bits']:
            require(threshold[key] == records[0][key], f'threshold {key} differs from Rust record')
    inventory = array('Q', inventory_lines(checked_file(base, manifest['inventory'])))
    require(len(inventory) == manifest['inventory']['documents'], 'inventory count differs')
    require(manifest['shards'], 'no shards')
    out = Path(out)
    out.mkdir()
    totals = Counter()
    routes = Counter()
    summaries = []
    neighbors = [[None, None] for _ in thresholds]
    outputs = [out.joinpath(f'{item["name"]}.ids.json').open('xb') for item in thresholds]
    hit_counts = [0] * len(thresholds)
    try:
        for stripe, shard in enumerate(manifest['shards']):
            require((base / shard['exit_code']).read_text().strip() == '0', 'shard process did not succeed')
            selected_path = checked_file(base, shard['ordinals'])
            selected = read_json(selected_path)
            require(isinstance(selected, list) and selected, 'empty or invalid shard selection')
            require(all(positive_integer(ordinal) for ordinal in selected), 'bad shard ordinal')
            require(selected == list(inventory[stripe::len(manifest['shards'])]), 'shard differs from inventory stripe')
            report_path = base / shard['reference']
            report = read_json(report_path)
            require(report['ordinals_sha256'] == shard['ordinals']['sha256'], 'selected ordinal hash differs')
            if manifest['scope'] == 'complete':
                require(sum(segment['live_docs'] for segment in report['segments']) == len(inventory),
                        'complete inventory count differs from live index')
            ordered, near, counts, route_counts, report_hash, keys = reduce_shard(report_path, selected, thresholds, manifest)
            head_path = out / f'shard-{stripe:02d}.heads.txt'
            with head_path.open('x') as heads:
                for segment, head in sorted(keys):
                    heads.write(f'{segment} {head:08x}\n')
            totals.update(counts)
            totals['documents'] += len(selected)
            routes.update(route_counts)
            for index, ids in enumerate(ordered):
                write_json(out / f'shard-{stripe:02d}.{thresholds[index]["name"]}.ids.json', ids)
                hit_counts[index] += len(ids)
                for side in range(2):
                    candidate, prior = near[index][side], neighbors[index][side]
                    if candidate is not None and nearer(candidate, prior, side == 0):
                        neighbors[index][side] = candidate
            summaries.append({'reference':str(report_path), 'reference_sha256':report_hash,
                              'documents':len(selected), 'counts':counts, 'routes':route_counts})
        require(totals['documents'] == manifest['inventory']['documents'], 'inventory count differs')
        with ExitStack() as stack:
            heads = [stack.enter_context((out / f'shard-{stripe:02d}.heads.txt').open())
                     for stripe in range(len(manifest['shards']))]
            previous = None
            for head in heapq.merge(*heads):
                require(head != previous, 'repeated segment/value head across shards')
                previous = head
        for index, output in enumerate(outputs):
            pieces = [read_json(out / f'shard-{stripe:02d}.{thresholds[index]["name"]}.ids.json')
                      for stripe in range(len(manifest['shards']))]
            count = 0
            previous = 0
            for ordinal in heapq.merge(*pieces):
                require(ordinal > previous, 'duplicate result ordinal across shards')
                output.write((('[\n' if count == 0 else ',\n') + f'  {ordinal}').encode())
                count += 1
                previous = ordinal
            require(count == hit_counts[index], 'aggregate hit count differs')
            output.write(b'\n]\n' if count else b'[]\n')
    finally:
        for output in outputs:
            output.close()
    results = []
    for index, threshold in enumerate(thresholds):
        path = out / f'{threshold["name"]}.ids.json'
        results.append({'query':threshold, 'file':path.name, 'sha256':sha256(path), 'hits':hit_counts[index],
                        'method':'derived from rows; inclusive exact squared-chord comparison and document OR',
                        'nearest_value_below_or_at_threshold':neighbors[index][0][1] if neighbors[index][0] else None,
                        'nearest_value_above_threshold':neighbors[index][1][1] if neighbors[index][1] else None})
    summary = {'version':1, 'manifest_sha256':sha256(manifest_path), 'counts':dict(totals), 'routes':dict(routes),
               'primary_ids_byte_identical_in_every_shard':True,
               'neighbor_ties':'smallest source line, then segment ID and value head; shard report checks preserve Rust iteration order',
               'shards':summaries, 'results':results}
    write_json(out / 'reduction.json', summary)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--manifest', required=True, type=Path)
    parser.add_argument('--out', required=True, type=Path)
    args = parser.parse_args()
    summary = reduce_manifest(args.manifest, args.out)
    print(json.dumps({'documents':summary['counts']['documents'], 'hits':[r['hits'] for r in summary['results']]}))


if __name__ == '__main__':
    main()
