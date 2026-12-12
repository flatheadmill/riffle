"""Exact controls for spherical arc support in homogeneous face rectangles.

Coordinates are exact dyadic values of binary64 inputs. Nonzero positive combinations of the
endpoints trace the minor spherical arc; opposite directions are rejected.
"""
import argparse
from bisect import bisect_right
from collections import Counter
from fractions import Fraction
from functools import lru_cache
import hashlib
import json
import math
from pathlib import Path
import struct

OWNER_MARGIN = Fraction(1, 1 << 50)


def frame(face, p):
    x, y, z = p
    return [(y,z,x),(-x,z,y),(-x,-y,z),(-z,-y,-x),(-z,x,-y),(y,x,-z)][face]


def interval(a, b, face, bounds):
    a, b = [tuple(Fraction(x) for x in p) for p in (a,b)]
    if not any(a) or not any(b):
        raise ValueError('zero endpoint')
    cross = (a[1]*b[2]-a[2]*b[1], a[2]*b[0]-a[0]*b[2], a[0]*b[1]-a[1]*b[0])
    if not any(cross) and sum(x*y for x,y in zip(a,b)) < 0:
        raise ValueError('antipodal directions')
    lo_u,hi_u,lo_v,hi_v = map(Fraction,bounds)
    assert lo_u <= hi_u and lo_v <= hi_v
    def halfspaces(p):
        u,v,w = frame(face,p)
        return (w, u-lo_u*w, hi_u*w-u, v-lo_v*w, hi_v*w-v)
    low, high = Fraction(0), Fraction(1)
    for qa,qb in zip(halfspaces(a),halfspaces(b)):
        slope = qb-qa
        if slope > 0:
            low = max(low,-qa/slope)
        elif slope < 0:
            high = min(high,-qa/slope)
        elif qa < 0:
            return None
        if low > high:
            return None
    return low,high


def gaps(intervals):
    result=[]
    covered=Fraction(0)
    for low,high in sorted(intervals):
        if low > covered:
            result.append((covered,low))
        covered=max(covered,high)
    if covered < 1:
        result.append((covered,Fraction(1)))
    return result


def from_bits(value):
    return struct.unpack('>d', bytes.fromhex(value))[0]


def point(values):
    return tuple(Fraction.from_float(from_bits(v)) for v in values)


def check_outside_state(member):
    assert not member['closed'] or member.get('contains_hilbert_start') is False, (
        member['collection'], member['member'], member['source_line'],
        'closed member initial state differs from the regional reference')


def check_frame(sample):
    u, v, w = frame(sample['face'], point(sample['xyz_bits']))
    assert w != 0
    # Exact quotient conversion must match the engine's rounded division.
    for x, expected in zip((u, v), sample['uv_bits']):
        actual = float(x / w)
        assert ((actual == 0.0 and from_bits(expected) == 0.0)
                or struct.pack('>d', actual).hex() == expected), 'frame quotient mismatch'
    preferred = sample.get('preferred_face')
    assert preferred is None or 0 <= preferred < 6
    if preferred == sample['face']:
        assert w > 0, 'preferred face must have positive w'
        assert w >= max(abs(u), abs(v)), 'preferred face must use a largest coordinate'
        return True
    return False


def cell_range(cell_id):
    cell = int(cell_id, 16)
    low_bit = cell & -cell
    assert 0 < cell < (6 << 61), 'invalid face or cell id'
    assert low_bit <= (1 << 60) and (low_bit.bit_length() - 1) % 2 == 0
    return cell - low_bit + 1, cell + low_bit - 1


@lru_cache(maxsize=8192)
def nominal_bounds(cell_id):
    cell_range(cell_id)
    cell = int(cell_id, 16)
    level = 30 - ((cell & -cell).bit_length() - 1) // 2
    orientation = (cell >> 61) & 1
    positions = ((0, 1, 3, 2), (0, 2, 3, 1), (3, 2, 0, 1), (3, 1, 0, 2))
    deltas = (1, 0, 0, 3)
    i = j = 0
    # Decode one Hilbert child at a time, without the engine's lookup table.
    for depth in range(1, level + 1):
        position = (cell >> (2 * (30 - depth) + 1)) & 3
        ij = positions[orientation][position]
        i = (i << 1) | (ij >> 1)
        j = (j << 1) | (ij & 1)
        orientation ^= deltas[position]
    size = 1 << (30 - level)

    def uv(index):
        s = index * 2.0**-30
        if s >= 0.5:
            return (1.0 / 3.0) * (4.0 * s * s - 1.0)
        return (1.0 / 3.0) * (1.0 - 4.0 * (1.0 - s) * (1.0 - s))

    return tuple(uv(index * size) for index in (i, i + 1, j, j + 1))


def complement_ids(cell_ids):
    ids = sorted(int(cell, 16) for cell in cell_ids)
    disjoint_ranges([{'cell_id': f'{cell:016x}'} for cell in ids])

    def visit(cell, start, end):
        if start == end:
            yield f'{cell:016x}'
            return
        if ids[start] == cell:
            assert end == start + 1
            return
        low_bit = cell & -cell
        assert low_bit > 1
        assert cell - low_bit < ids[start] <= ids[end - 1] < cell + low_bit
        child_bit = low_bit >> 2
        for child in range(cell - low_bit + child_bit, cell + low_bit, 2 * child_bit):
            split = bisect_right(ids, child + child_bit - 1, start, end)
            yield from visit(child, start, split)
            start = split
        assert start == end

    start = 0
    for face in range(6):
        root = (2 * face + 1) << 60
        end = bisect_right(ids, root + (1 << 60) - 1, start)
        yield from visit(root, start, end)
        start = end
    assert start == len(ids)


@lru_cache(maxsize=8192)
def owner_bounds(cell_id):
    lo_u, hi_u, lo_v, hi_v = map(Fraction.from_float, nominal_bounds(cell_id))
    return (lo_u - OWNER_MARGIN, hi_u + OWNER_MARGIN,
            lo_v - OWNER_MARGIN, hi_v + OWNER_MARGIN)


def face_boxes(a, b):
    result = []
    for face in range(6):
        au, av, aw = frame(face, a)
        bu, bv, bw = frame(face, b)
        if aw <= 0 and bw <= 0:
            result.append(('away', None))
        elif aw > 0 and bw > 0:
            u = (au / aw, bu / bw)
            v = (av / aw, bv / bw)
            result.append(('box', (min(u), max(u), min(v), max(v))))
        else:
            result.append(('mixed', None))
    return result


def strictly_separated(a, b):
    return a[1] < b[0] or a[0] > b[1] or a[3] < b[2] or a[2] > b[3]


def check_owner_margin(edges, members):
    cells_checked = away = separated = clipped = failed = 0
    partitions_checked = partition_cells = open_failed = 0
    failures = []
    collections = {}
    for key, edge in edges.items():
        population = collections.setdefault(key[0], {'edges_checked': 0, 'failed_edges': 0})
        population['edges_checked'] += 1
        a, b = edge['a'], edge['b']
        # Validate the arc even if every later face-box test rejects it.
        interval(a, b, 0, (-1, 1, -1, 1))
        boxes = face_boxes(a, b)
        omitted = list(complement_ids([o['cell_id'] for o in edge['occurrences']]))
        check_partition(edge['occurrences'], [{'cell_id': cell} for cell in omitted])
        partitions_checked += 1
        partition_cells += len(omitted)
        for cell in omitted:
            cells_checked += 1
            face = int(cell, 16) >> 61
            kind, box = boxes[face]
            if kind == 'away':
                away += 1
                continue
            bounds = owner_bounds(cell)
            if kind == 'box' and strictly_separated(box, bounds):
                separated += 1
                continue
            clipped += 1
            overlap = interval(a, b, face, bounds)
            if overlap is not None:
                failed += 1
                open_failed += not members[key[:2]]['closed']
                population['failed_edges'] += 1
                if len(failures) < 50:
                    failures.append({
                        'collection': key[0], 'member': key[1], 'edge': key[2],
                        'source_line': members[key[:2]]['source_line'],
                        'closed_member': members[key[:2]]['closed'],
                        'omitted_cell': cell, 'face': face,
                        'parameter_interval': [str(t) for t in overlap],
                    })
                # One failure disproves this edge's margin. Keep checking other edges.
                break
    return {
        'margin_uv': str(OWNER_MARGIN), 'margin_in_epsilon': 4,
        'location_bound_in_epsilon': '37/12',
        'method': 'exact per-edge complementary cells expanded by rational 4*2^-52; exact endpoint-box prefilter; touching is not excluded',
        'scope': 'every edge of the exported members, separately within each collection; exhaustive query members or selected stored members as identified by the input manifest; open-member margins check the builder, not a parity requirement',
        'failure_interpretation': 'the margin is sufficient, not necessary; a failure alone is not proof of an incorrect query result',
        'premises': 'reviewed binary64 point-location bound; nominal interior coverage and checked centre states; complete parity shares the engine crossing primitive',
        'collections': collections, 'edges_checked': len(edges), 'failed_edges': failed,
        'open_member_failed_edges': open_failed,
        'complement_partitions_checked': partitions_checked, 'complement_cells_validated': partition_cells,
        'omitted_cells_examined': cells_checked, 'away_face_rejections': away,
        'exact_box_rejections': separated, 'interval_checks': clipped,
        'first_failure_per_edge': failures, 'failures_truncated': failed > len(failures),
        'geometric_listing_margin_pass': failed == 0,
    }


def check_cell(record):
    cell = int(record['cell_id'], 16)
    cell_range(record['cell_id'])
    assert record['face'] == cell >> 61
    assert record['level'] == 30 - ((cell & -cell).bit_length() - 1) // 2
    expected = [struct.pack('>d', v).hex() for v in nominal_bounds(record['cell_id'])]
    assert record['bounds_bits']['nominal'] == expected, (
        record['cell_id'], 'nominal bounds mismatch')
    u, v, w = frame(record['face'], point(record['center_bits']))
    lo_u, hi_u, lo_v, hi_v = point(record['bounds_bits']['nominal'])
    assert -1 <= lo_u < hi_u <= 1 and -1 <= lo_v < hi_v <= 1
    assert w > 0 and lo_u * w < u < hi_u * w and lo_v * w < v < hi_v * w, (
        record['cell_id'], 'centre is not strictly inside nominal cell')


def disjoint_ranges(cells):
    ranges = sorted(cell_range(cell['cell_id']) for cell in cells)
    assert all(a[1] < b[0] for a, b in zip(ranges, ranges[1:])), (
        'duplicate or nested cells')
    return ranges


def check_partition(listed, omitted):
    ranges = disjoint_ranges(listed + omitted)
    assert ranges and ranges[0][0] == 1 and ranges[-1][1] == (6 << 61) - 1
    assert all(a[1] + 2 == b[0] for a, b in zip(ranges, ranges[1:])), (
        'listed and omitted cells do not cover every leaf range')


def check_interiors(members, listed, omitted, nominal_gaps):
    blocked = {(gap['collection'], gap['member']) for gap in nominal_gaps}
    findings = []
    skipped = []
    checked = 0
    count = 0
    for key, member in members.items():
        disjoint_ranges(listed[key])
        if not member['closed']:
            assert not omitted[key], 'open member has an interior complement'
            continue
        check_partition(listed[key], omitted[key])
        count += len(omitted[key])
        if key in blocked:
            skipped.append({'collection': key[0], 'member': key[1]})
            continue
        checked += 1
        for cell in omitted[key]:
            if cell['complete_center_inside']:
                findings.append({
                    'collection': key[0], 'member': key[1],
                    'source_line': member['source_line'], 'cell_id': cell['cell_id'],
                })
    failed = {(cell['collection'], cell['member']) for cell in findings}
    return {
        'scope': 'nominal closed-cell interior coverage, gated by member boundary coverage; not floating-point owner-cell discovery',
        'checked_closed_members': checked, 'passed_closed_members': checked - len(failed),
        'failed_closed_members': len(failed), 'blocked_closed_members': len(skipped),
        'omitted_cells': count,
        'members_blocked_by_boundary_gaps': skipped, 'inside_omitted_cells': findings,
        'pass': None if skipped else not findings,
    }


def dot(a,b):
    return sum(x*y for x,y in zip(a,b))


def cross(a,b):
    return (a[1]*b[2]-a[2]*b[1], a[2]*b[0]-a[0]*b[2], a[0]*b[1]-a[1]*b[0])


def gap_size(a,b,low,high):
    p=tuple(x+(y-x)*low for x,y in zip(a,b))
    q=tuple(x+(y-x)*high for x,y in zip(a,b))
    n=cross(p,q)
    radians=math.atan2(math.sqrt(float(dot(n,n))),float(dot(p,q)))
    middle=tuple(x+y for x,y in zip(p,q))
    axis=max(range(3),key=lambda i:abs(middle[i]))
    face=axis if middle[axis]>=0 else axis+3
    pu,pv,pw=frame(face,p)
    qu,qv,qw=frame(face,q)
    uv=float(max(abs(pu/pw-qu/qw),abs(pv/pw-qv/qw))) if pw>0 and qw>0 else None
    return {'parameter_bounds':[str(low),str(high)],'approximate_radians':radians,'midpoint_face':face,'uv_width_on_midpoint_face':uv}


def check(directory, drop_listing=None, flip_center=None, owner_margin=False):
    manifest=json.loads((directory/'manifest.json').read_text())
    has_interiors = manifest['version'] >= 3
    assert not owner_margin or has_interiors, 'owner margin requires version 3 interior data'
    for name in ['members','listings'] + (['omitted'] if has_interiors else []):
        with (directory/f'{name}.jsonl').open('rb') as stream:
            actual=hashlib.file_digest(stream,'sha256').hexdigest()
        assert actual==manifest[f'{name}_sha256'],f'{name} hash mismatch'
    members={}
    edges={}
    frame_checks=0
    frame_sign_checks=0
    for line in (directory/'members.jsonl').read_text().splitlines():
        member=json.loads(line)
        key=(member['collection'],member['member'])
        assert key not in members
        check_outside_state(member)
        members[key]=member
        for edge in member['edges']:
            edge_key=(*key,edge['index'])
            assert edge_key not in edges
            edges[edge_key]={'a':point(edge['a_bits']),'b':point(edge['b_bits']),'intervals':{p:[] for p in ['nominal','padded','support']},'occurrences':[]}
        for sample in member['frame_checks']:
            if manifest['version'] >= 2:
                assert 'preferred_face' in sample, (key, 'missing preferred face')
            try:
                frame_sign_checks += check_frame(sample)
            except AssertionError as error:
                raise AssertionError((key, sample['face'], str(error))) from error
            frame_checks+=1
        if manifest['version'] >= 2:
            assert sum(s['preferred_face'] == s['face'] for s in member['frame_checks']) == 2
    assert len(members)==manifest['members']
    listed = {key: [] for key in members}
    omitted = {key: [] for key in members}
    if has_interiors:
        roots = manifest['nominal_face_bounds_bits']
        assert len(roots) == 6
        assert all(point(bounds) == (-1, 1, -1, 1) for bounds in roots)
        omitted_count = 0
        for line in (directory/'omitted.jsonl').read_text().splitlines():
            cell = json.loads(line)
            key = (cell['collection'], cell['member'])
            assert key in members and members[key]['closed']
            check_cell(cell)
            omitted[key].append(cell)
            omitted_count += 1
        assert omitted_count == manifest['omitted_cells']
    unsupported_edges={p:0 for p in ['nominal','padded','support']}
    values={}
    mismatched_centers=[]
    listing_count=0
    dropped=0
    flipped=0
    center_mutation_candidate=None
    interior_mutation_candidate=None
    for line in (directory/'listings.jsonl').read_text().splitlines():
        listing=json.loads(line)
        listing_count+=1
        key=(listing['collection'],listing['member'])
        assert key in members
        if has_interiors:
            check_cell(listing)
        if drop_listing==(*key,listing['cell_id']):
            if has_interiors and members[key]['closed']:
                # The removed cell joins the complement. Its complete centre state
                # was exported independently, not inferred from the stored flag.
                omitted[key].append(listing)
            dropped+=1
            continue
        listed[key].append(listing)
        if flip_center==(*key,listing['cell_id']):
            listing['contains_center']=not listing['contains_center']
            flipped+=1
        if members[key]['closed'] and (center_mutation_candidate is None or (not listing['edge_indices'] and not center_mutation_candidate['edge_free'])):
            center_mutation_candidate={'collection':key[0],'member':key[1],'cell_id':listing['cell_id'],'edge_free':not listing['edge_indices']}
        if members[key]['closed'] and not listing['edge_indices'] and listing['complete_center_inside']:
            interior_mutation_candidate = interior_mutation_candidate or {
                'collection': key[0], 'member': key[1], 'cell_id': listing['cell_id']}
        value_key=(key[0],members[key]['value_head'],listing['cell_id'])
        support=values.setdefault(value_key,{p:False for p in unsupported_edges})
        if listing['contains_center']!=listing['complete_center_inside']:
            mismatched_centers.append({'collection':key[0],'member':key[1],'cell_id':listing['cell_id'],'source_line':members[key]['source_line'],'stored':listing['contains_center'],'complete':listing['complete_center_inside']})
        for padding in support:
            support[padding] |= listing['complete_center_inside']
        for index in listing['edge_indices']:
            edge_key=(*key,index)
            assert edge_key in edges,('listing names an edge outside complete member inventory',edge_key)
            edge=edges[edge_key]
            occurrence={'cell_id':listing['cell_id'],'face':listing['face']}
            for padding in unsupported_edges:
                result=interval(edge['a'],edge['b'],listing['face'],point(listing['bounds_bits'][padding]))
                occurrence[padding]=result
                if result is None:
                    unsupported_edges[padding]+=1
                else:
                    edge['intervals'][padding].append(result)
                    support[padding]=True
            edge['occurrences'].append(occurrence)
    assert listing_count==manifest['listings']
    assert dropped==(1 if drop_listing else 0)
    assert flipped==(1 if flip_center else 0)
    coverage={p:[] for p in unsupported_edges}
    missing=[]
    mutation_candidate=None
    for key,edge in edges.items():
        if not edge['occurrences']:
            missing.append({'collection':key[0],'member':key[1],'edge':key[2],'source_line':members[key[:2]]['source_line']})
        for padding in coverage:
            for low,high in gaps(edge['intervals'][padding]):
                coverage[padding].append({'collection':key[0],'member':key[1],'edge':key[2],'source_line':members[key[:2]]['source_line'],**gap_size(edge['a'],edge['b'],low,high)})
        if mutation_candidate is None and len(edge['occurrences'])>1 and not gaps(edge['intervals']['padded']):
            for removed in edge['occurrences']:
                remaining=[o['padded'] for o in edge['occurrences'] if o is not removed and o['padded'] is not None]
                if gaps(remaining):
                    mutation_candidate={'collection':key[0],'member':key[1],'cell_id':removed['cell_id'],'edge':key[2]}
                    break
    unsupported_values={p:[{'collection':key[0],'value_head':key[1],'cell_id':key[2]} for key,value in values.items() if not value[p]] for p in unsupported_edges}
    success=not coverage['padded'] and not unsupported_values['support'] and not mismatched_centers
    interior = check_interiors(members, listed, omitted, coverage['nominal']) if has_interiors else None
    if interior is None:
        interior_status = f"not run: export version {manifest['version']} has no omitted-cell data"
    elif interior['pass'] is None:
        interior_status = 'blocked: some members failed nominal boundary coverage'
    else:
        interior_status = 'passed' if interior['pass'] else 'failed'
    counts=Counter(len(edge['occurrences']) for edge in edges.values())
    ordinary_pass = success and not coverage['nominal'] and (interior is None or interior['pass'] is True)
    margin = check_owner_margin(edges, members) if owner_margin else None
    if margin is not None:
        margin['candidate_discovery_pass'] = ordinary_pass and margin['geometric_listing_margin_pass']
    return {
        'scope':manifest['identity'],'input_manifest_sha256':hashlib.sha256((directory/'manifest.json').read_bytes()).hexdigest(),
        'method':'exact dyadic endpoints and actual binary64 homogeneous bounds; interval arithmetic uses rationals; gap angular/UV sizes are diagnostic conversions',
        'limitations':'Selected stored values unless scope is an exhaustive query export. Complete parity shares the engine crossing primitive and requires false initial state for closed members. Nominal interior coverage is geometric, not exact floating-point owner-cell discovery. Does not reconstruct merge origin. P+E is a reported region, not a certified universal support bound.',
        'drop_listing':drop_listing,'flip_center':flip_center,'members':len(members),'edges':len(edges),'listings_read':listing_count,'frame_checks':frame_checks,'frame_sign_checks':frame_sign_checks,
        'edge_listing_counts':{'histogram':dict(sorted(counts.items())), 'multi_listing_edges':sum(n for count,n in counts.items() if count>1), 'maximum_listings_per_edge':max(counts,default=0)},
        'edges_without_listings':missing,'coverage_gaps':coverage,'unsupported_edge_occurrences':unsupported_edges,
        'nominal_interior':interior, 'interior_listing_mutation_candidate':interior_mutation_candidate,
        'nominal_interior_status':interior_status,
        'owner_margin':margin,
        'nominal_bound_checks':listing_count + manifest['omitted_cells'] if has_interiors else None,
        'unsupported_value_listings':unsupported_values,'center_state_mismatches':mismatched_centers,'required_listing_mutation_candidate':mutation_candidate,'center_mutation_candidate':center_mutation_candidate,
        'maximum_nominal_gap_uv':max((g['uv_width_on_midpoint_face'] or 0 for g in coverage['nominal']),default=0),
        'padded_coverage_and_extended_support_pass':success,
        'nominal_coverage_pass':not coverage['nominal'],
        'ordinary_checks_pass':ordinary_pass,
        'pass':ordinary_pass and (margin is None or margin['geometric_listing_margin_pass']),
    }


def work_preflight(directory, max_bound_records, max_edge_occurrences, max_owner_cells, owner_margin, max_complete_edges=None):
    """Count work without rational clipping; stopped counts are explicit lower bounds."""
    for limit in (max_bound_records, max_edge_occurrences, max_owner_cells, max_complete_edges):
        assert limit is None or limit >= 0, 'work limits must be nonnegative'
    manifest_path = directory / 'manifest.json'
    manifest = json.loads(manifest_path.read_text())
    bounds = manifest['listings'] + manifest.get('omitted_cells', 0)
    report = {
        'input_manifest_sha256': hashlib.sha256(manifest_path.read_bytes()).hexdigest(),
        'scope': manifest['identity'],
        'limits': {'bound_records': max_bound_records, 'edge_occurrences': max_edge_occurrences,
                   'owner_complement_cells': max_owner_cells, 'complete_edges': max_complete_edges},
        'bound_records': {'count': bounds, 'basis': 'declared manifest count'},
        'input_hashes_verified': False,
        'ordinary_allowed': True, 'owner_allowed': owner_margin,
    }
    if max_bound_records is not None and bounds > max_bound_records:
        report.update(ordinary_allowed=False, owner_allowed=False, stopped_stage='bound records')
        return report
    names = ['members', 'listings'] + (['omitted'] if manifest['version'] >= 3 else [])
    for name in names:
        with (directory / f'{name}.jsonl').open('rb') as source:
            actual = hashlib.file_digest(source, 'sha256').hexdigest()
        assert actual == manifest[f'{name}_sha256'], f'{name} hash mismatch'
    report['input_hashes_verified'] = True
    edge_cells = {}
    member_count = 0
    with (directory / 'members.jsonl').open() as source:
        for line in source:
            member = json.loads(line)
            member_count += 1
            for edge in member['edges']:
                key = member['collection'], member['member'], edge['index']
                assert key not in edge_cells, ('duplicate edge', key)
                edge_cells[key] = []
                if max_complete_edges is not None and len(edge_cells) > max_complete_edges:
                    report.update(ordinary_allowed=False, owner_allowed=False, stopped_stage='complete edge inventory')
                    report['complete_edges'] = {'count': len(edge_cells), 'complete': False,
                        'basis': 'lower bound', 'stopped_at': {'collection':key[0], 'member':key[1], 'edge':key[2]}}
                    return report
    assert member_count == manifest['members']
    report['complete_edges'] = {'count': len(edge_cells), 'complete': True, 'basis': 'exact count'}
    occurrences = listing_count = 0
    with (directory / 'listings.jsonl').open() as source:
        for line in source:
            listing = json.loads(line)
            listing_count += 1
            occurrences += len(listing['edge_indices'])
            if max_edge_occurrences is not None and occurrences > max_edge_occurrences:
                report.update(ordinary_allowed=False, owner_allowed=False, stopped_stage='edge occurrences')
                report['edge_occurrences'] = {'count': occurrences, 'complete': False,
                    'basis': 'lower bound', 'stopped_at_listing': listing_count}
                return report
            for edge in listing['edge_indices']:
                key = listing['collection'], listing['member'], edge
                assert key in edge_cells, ('unknown edge', key)
                edge_cells[key].append(listing['cell_id'])
    assert listing_count == manifest['listings']
    report['edge_occurrences'] = {'count': occurrences, 'complete': True, 'basis': 'exact count'}
    report['edges'] = len(edge_cells)
    if owner_margin:
        assert manifest['version'] >= 3, 'owner margin requires version 3 interior data'
        count = 0
        for key, cells in edge_cells.items():
            for cell in complement_ids(cells):
                count += 1
                if max_owner_cells is not None and count > max_owner_cells:
                    report.update(owner_allowed=False, stopped_stage='owner complement')
                    report['owner_complement_cells'] = {'count': count, 'complete': False,
                        'basis': 'lower bound', 'stopped_at': {'collection': key[0], 'member': key[1],
                                                           'edge': key[2], 'omitted_cell': cell}}
                    return report
        report['owner_complement_cells'] = {'count': count, 'complete': True, 'basis': 'exact count'}
    return report


def check_with_limits(directory, owner_margin=False, max_bound_records=None,
                      max_edge_occurrences=None, max_owner_cells=None, max_complete_edges=None):
    preflight = work_preflight(directory, max_bound_records, max_edge_occurrences,
                               max_owner_cells, owner_margin, max_complete_edges)
    if not preflight['ordinary_allowed']:
        return {'scope': preflight['scope'], 'input_manifest_sha256': preflight['input_manifest_sha256'],
                'status': 'not completed: work budget', 'work_preflight': preflight,
                'ordinary_checks_pass': None, 'owner_margin': None, 'pass': None}
    report = check(directory, owner_margin=preflight['owner_allowed'])
    report['work_preflight'] = preflight
    if owner_margin and not preflight['owner_allowed']:
        report['owner_margin'] = {'status': 'not run: complement work budget',
                                  'geometric_listing_margin_pass': None, 'candidate_discovery_pass': None}
        report['pass'] = False if report['ordinary_checks_pass'] is False else None
    elif owner_margin:
        assert report['owner_margin']['complement_cells_validated'] == preflight['owner_complement_cells']['count']
    report['status'] = 'passed' if report['pass'] is True else ('failed' if report['pass'] is False else 'not completed: work budget')
    return report


def exit_status(report):
    return 0 if report['pass'] is True else (1 if report['pass'] is False else 2)


def main():
    parser=argparse.ArgumentParser(description='Check a raw Sphere listing export with exact rational intervals.')
    parser.add_argument('export',type=Path)
    parser.add_argument('--out',type=Path,required=True)
    parser.add_argument('--drop-listing',nargs=3,metavar=('COLLECTION','MEMBER','CELL'),help='Mutation control: omit one exported member listing.')
    parser.add_argument('--flip-center',nargs=3,metavar=('COLLECTION','MEMBER','CELL'),help='Mutation control: flip one exported contains_center flag.')
    parser.add_argument('--check-owner-margin', action='store_true', help='Check the exact per-edge listing margin required by point ownership.')
    parser.add_argument('--max-bound-records', type=int)
    parser.add_argument('--max-edge-occurrences', type=int)
    parser.add_argument('--max-owner-complement-cells', type=int)
    parser.add_argument('--max-complete-edges', type=int)
    args=parser.parse_args()
    drop=(args.drop_listing[0],int(args.drop_listing[1]),args.drop_listing[2]) if args.drop_listing else None
    flip=(args.flip_center[0],int(args.flip_center[1]),args.flip_center[2]) if args.flip_center else None
    limits = (args.max_bound_records, args.max_edge_occurrences, args.max_owner_complement_cells, args.max_complete_edges)
    if any(limit is not None for limit in limits):
        assert drop is None and flip is None, 'budget preflight is not a mutation control'
        assert args.max_owner_complement_cells is None or args.check_owner_margin, 'owner limit needs owner check'
        report = check_with_limits(args.export, args.check_owner_margin, *limits)
    else:
        report=check(args.export,drop,flip,args.check_owner_margin)
    with args.out.open('x') as out:
        json.dump(report,out,indent=2)
        out.write('\n')
    print(json.dumps({k:report[k] for k in ['members','edges','listings_read','frame_checks','frame_sign_checks','edge_listing_counts','nominal_interior_status','status','pass'] if k in report}))
    raise SystemExit(exit_status(report))


if __name__=='__main__':
    main()
