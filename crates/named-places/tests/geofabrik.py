"""Run with python3 crates/named-places/tests/geofabrik.py (requires osmium-tool)."""

import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "geofabrik", Path(__file__).resolve().parents[1] / "scripts/geofabrik.py"
)
geo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(geo)


class Conversion(unittest.TestCase):
    def test_shape_precedence(self):
        for tags, expected in [
            ({"area": "yes", "highway": "residential"}, ("polygon", "area=yes")),
            ({"area": "no", "building": "yes"}, ("line", "area=no")),
            ({"leisure": "park", "railway": "rail"}, ("line", "mixed_linear")),
            ({"waterway": "river"}, ("line", "linear_tag")),
            ({"natural": "water"}, ("polygon", "area_tag")),
            ({"waterway": "riverbank"}, ("polygon", "area_tag")),
            ({"unfamiliar": "yes"}, ("line", "fallback_line")),
        ]:
            self.assertEqual(geo.way_policy(tags, True), expected)
            self.assertEqual(geo.way_policy(tags, False), ("line", "open_way"))
        self.assertFalse(geo.valid_geometry({"type": "LineString", "coordinates": [[0, 0]]}, "line"))
        self.assertFalse(geo.valid_geometry({"type": "Point", "coordinates": [0, 91]}, "point"))

    def test_source_reconciliation(self):
        ring = '<nd ref="1"/><nd ref="2"/><nd ref="3"/><nd ref="1"/>'
        xml = f"""<osm version="0.6">
          <node id="1" lon="1" lat="1"/>
          <node id="2" lon="2" lat="1"/>
          <node id="3" lon="2" lat="2"/>
          <node id="4" lon="3" lat="3">
            <tag k="@id" v="001"/><tag k="@type" v="true"/>
            <tag k="punct:,=" v="A,B=C % 派 🦊"/>
          </node>
          <way id="10">{ring}</way>
          <way id="11">{ring}<tag k="building" v="yes"/></way>
          <way id="12">{ring}<tag k="leisure" v="park"/><tag k="highway" v="track"/></way>
          <way id="13"><nd ref="1"/><nd ref="2"/><tag k="area" v="yes"/></way>
          <way id="14"><nd ref="1"/><nd ref="99"/><tag k="highway" v="track"/></way>
          <relation id="20"><member type="way" ref="10" role="outer"/>
            <tag k="type" v="multipolygon"/><tag k="id" v="unrelated"/><tag k="landuse" v="grass"/>
          </relation>
          <relation id="21"><member type="way" ref="100" role="outer"/>
            <tag k="type" v="boundary"/><tag k="name" v="Lost"/>
          </relation>
          <relation id="22"><member type="way" ref="10" role=""/>
            <tag k="type" v="route"/>
          </relation>
          <relation id="23"><member type="relation" ref="20" role="outer"/>
            <tag k="type" v="multipolygon"/>
          </relation>
        </osm>"""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pbf = root / "fixture.osm.pbf"
            subprocess.run(["osmium", "cat", "-F", "osm", "-", "-o", pbf],
                           input=xml.encode(), check=True)
            dest = root / "corpus"
            geo.convert(pbf, dest)
            report = json.loads((dest / "manifest.json").read_bytes())
            data = dest / "features.geojsonseq"
            self.assertEqual(report["files"][data.name], geo.digest(data))
            rows = []
            with data.open("rb") as stream:
                for line in stream:
                    self.assertEqual((line[:1], line[-1:]), (b"\x1e", b"\n"))
                    rows.append(json.loads(line[1:]))
            self.assertEqual([r["id"] for r in rows], ["n4", "a22", "w12", "w13", "a41"])
            self.assertEqual(rows[0]["properties"], {
                "@id": "001", "@type": "true", "punct:,=": "A,B=C % 派 🦊",
            })
            self.assertEqual(rows[1]["source"]["ordinal"], 6)
            self.assertEqual(rows[2]["source"]["decision"], "mixed_linear")
            self.assertEqual(rows[-1]["source"]["entity"], "r20")
            self.assertEqual(rows[-1]["properties"], {
                "type": "multipolygon", "id": "unrelated", "landuse": "grass",
            })
            self.assertEqual(report["counts"]["untagged"], 4)
            self.assertEqual(report["counts"]["open_area_yes"], 1)
            self.assertEqual(report["counts"]["relation_type_removed"], 1)
            with (dest / "exceptions.jsonl").open() as records:
                self.assertEqual([(e["entity"], e["reason"], e["member"])
                                  for e in map(json.loads, records)], [
                    ("w14", "missing_way_node", "n99"),
                    ("r21", "incomplete_member_way", "w100"),
                    ("r22", "non_area_relation", None),
                    ("r23", "nested_area_member", "r20"),
                ])
            with self.assertRaises(FileExistsError):
                geo.convert(pbf, dest)


if __name__ == "__main__":
    unittest.main()
