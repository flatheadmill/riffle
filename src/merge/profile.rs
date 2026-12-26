//! A profile is a sequence of exact named-places arguments and expected outcomes.
//! Never execute commands read back from an index.
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use serde::Serialize;
use serde_json::{json, Value};

use super::Result;

const SD: &str = "f108a6f65c5162016e58c10e494f990753a4e53ad00442facbeb86d9df5272e5";
const MI: &str = "d31dce2defeab1ea3f9b1d4b499faf3e2474b814810e47797bce6deef938a1f0";
const PARK: &str = "shape:polygon AND tags.leisure:park";
const FUZZY: &str = r#"shape:polygon AND tags.leisure:park AND label:$fuzzy("Riversdie Park")"#;
const RIVER: &str = r#"shape:line AND tags.waterway:river AND name:"James River""#;
const HIGHWAY: &str = r#"shape:line AND tags.highway:motorway AND route_ref:"I 90""#;
const PINE: &str = r#"tags.place:town AND label:$fuzzy("Pine Rigde") AND geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)"#;

#[derive(Serialize)]
pub(crate) struct Profile {
    name: &'static str,
    probes: Vec<Probe>,
}

#[derive(Serialize)]
struct Probe {
    args: Vec<String>,
    expect: Expect,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Expect {
    Count(u64),
    Ids(Vec<String>),
    SourceIds(Vec<String>),
    Refusal { candidates: usize, bound: usize },
    Sample,
    SampleCount,
}

impl Profile {
    fn add(&mut self, query: &str, options: &[&str], expect: Expect) {
        let mut args = vec!["search", "--dir", ".", "--query", query];
        args.extend_from_slice(options);
        self.probes.push(Probe {
            args: args.into_iter().map(str::to_owned).collect(),
            expect,
        });
    }

    fn count(&mut self, query: &str, count: u64) {
        self.add(query, &["--count"], Expect::Count(count));
    }

    fn ids(&mut self, query: &str, ids: &[&str]) {
        self.add(
            query,
            &[],
            Expect::Ids(ids.iter().map(|s| s.to_string()).collect()),
        );
    }

    fn source_ids(&mut self, query: &str, ids: &[&str]) {
        self.add(
            query,
            &["--max-candidates", "103", "--limit", "11"],
            Expect::SourceIds(ids.iter().map(|s| s.to_string()).collect()),
        );
    }

    fn refusal(&mut self, query: &str, candidates: usize, bound: usize) {
        self.add(
            query,
            &["--max-candidates", &bound.to_string()],
            Expect::Refusal { candidates, bound },
        );
    }

    pub(crate) fn new(conversion: &Value) -> Result<Self> {
        let source = conversion["source_sha256"]
            .as_str()
            .ok_or("missing PBF digest")?;
        let name = match source {
            SD => "south-dakota-251010",
            MI => "michigan-251010",
            _ => "snapshot",
        };
        let mut profile = Profile {
            name,
            probes: vec![],
        };
        profile.count(
            "*",
            conversion["counts"]["admitted"]
                .as_u64()
                .ok_or("missing admitted count")?,
        );
        // Small caller-supplied replay manifests need not have a shape ledger.
        if matches!(source, SD | MI)
            && !["line", "point", "polygon"]
                .iter()
                .all(|s| conversion["shapes"][*s].is_u64())
        {
            return Err("missing shape counts for historical snapshot".into());
        }
        if let Some(shapes) = conversion["shapes"].as_object() {
            for (shape, n) in shapes {
                profile.count(
                    &format!("shape:{shape}"),
                    n.as_u64().ok_or("invalid shape count")?,
                );
            }
        }
        let join = format!(
            r#"{FUZZY} AND geometry:$within(200ft, $query(shape:line AND tags.waterway:river AND label:$fuzzy("Jmaes River")))"#
        );
        let towns =
            format!("shape:point AND tags.place:town AND geometry:$within(1km, $query({HIGHWAY}))");
        match source {
            MI => {
                profile.source_ids(
                    r#"shape:point AND tags.place:city AND label:$fuzzy("Detriot")"#,
                    &["osm:n18994998"],
                );
                profile.source_ids(
                    &towns.replace("I 90", "I 75"),
                    &[
                        "osm:n10865643397",
                        "osm:n153891969",
                        "osm:n153898167",
                        "osm:n153962719",
                        "osm:n154092311",
                        "osm:n154165762",
                        "osm:n154179949",
                        "osm:n154293684",
                        "osm:n154321746",
                        "osm:n9162325988",
                    ],
                );
                let grand = join.replace("Jmaes River", "Grrand River");
                profile.source_ids(
                    &grand,
                    &["osm:w32728596", "osm:w493609623", "osm:w53332627"],
                );
                profile.refusal(&grand, 103, 102);
            }
            SD => profile.south_dakota(&join, &towns),
            _ => {
                for query in ["source_line:1", &join, &towns, PINE] {
                    profile.add(query, &[], Expect::Sample);
                    profile.add(query, &["--count"], Expect::SampleCount);
                }
            }
        }
        Ok(profile)
    }

    fn south_dakota(&mut self, join: &str, towns: &str) {
        let james = &["a1140129908"];
        let exact = format!(r#"{PARK} AND name:"Riverside Park""#);
        let within = format!("{exact} AND geometry:$within(200ft, $query({RIVER}))");
        self.ids(join, james);
        let parks = &["a31376889", "a956703268", "a1140129908", "a1678768300"];
        self.ids(&exact, parks);
        self.ids(FUZZY, parks);
        self.ids(
            &format!("tags.type:multipolygon AND {exact}"),
            &["a31376889"],
        );
        self.refusal(FUZZY, 4, 3);
        self.ids(&within, james);
        self.ids(&within.replace("200ft", "80ft"), &[]);
        self.ids(&within.replace("200ft", "90ft"), james);
        self.ids(
            &within.replace("James River", "Big Sioux River"),
            &["a956703268", "a1678768300"],
        );
        self.ids(&within.replace("James River", "Missouri River"), &[]);
        self.ids(r#"tags.gnis\:feature_id:"1257409""#, james);
        self.ids(
            &format!("{RIVER} AND geometry:$within(200ft, $query(representation_id:a1140129908))"),
            &["w219666055", "w324923313"],
        );
        let witness = "representation_id:w219666055 AND geometry:$intersects";
        self.ids(&format!("{witness}(-98.19865 44.36055, -98.19840 44.36055, -98.19840 44.36065, -98.19865 44.36065)"),
                 &["w219666055"]);
        let touch = format!("{witness}(-98.199 44.3608167, -98.1986432 44.3608167, -98.1986432 44.361, -98.199 44.361)");
        self.ids(&touch, &["w219666055"]);
        self.ids(&touch.replace("44.3608167", "44.360817"), &[]);
        self.ids(
            towns,
            &["n151563083", "n151586613", "n151607884", "n151913130"],
        );
        self.ids(
            &towns.replace("1km", "1010m"),
            &[
                "n151349585",
                "n151563083",
                "n151586613",
                "n151607884",
                "n151913130",
            ],
        );
        self.ids(&format!("population:>1000 AND {towns}"), &["n151607884"]);
        self.count(HIGHWAY, 676);
        self.count(&HIGHWAY.replace("route_ref", "tags.ref"), 354);
        self.ids(r#"source_id:"osm:w110477624" AND route_ref:"US 16 Truck" AND tags.ref:"I 90;US 14;US 16 Truck;SD 79""#, &["w110477624"]);
        self.ids(PINE, &["n30049581"]);
        self.ids(r#"label:"Wazíbló" AND tags.place:town"#, &["n30049581"]);
    }

    pub(crate) fn run(&self, executable: &Path, dir: &Path, dataset: &str) -> Result<Value> {
        let mut answers = vec![];
        let mut sample = None;
        for probe in &self.probes {
            let result = Command::new(executable)
                .current_dir(dir)
                .args(&probe.args)
                .output()?;
            let stdout = String::from_utf8(result.stdout)?;
            let stderr = String::from_utf8(result.stderr)?;
            let ok = result.status.success();
            let valid = match &probe.expect {
                Expect::Refusal { candidates, bound } => {
                    result.status.code() == Some(1)
                        && stdout.is_empty()
                        && stderr.contains(&format!("has {candidates} candidates"))
                        && stderr.contains(&format!("{bound}-candidate bound"))
                }
                _ if !ok => false,
                Expect::Count(n) => stdout.trim().parse::<u64>()? == *n,
                Expect::SampleCount => {
                    let (hits, candidates) = sample.take().ok_or("missing sample")?;
                    let n = stdout.trim().parse::<u64>()?;
                    hits == n.min(10) && n <= candidates
                }
                _ => {
                    let mut lines = stdout.lines();
                    let header: Value =
                        serde_json::from_str(lines.next().ok_or("missing hit header")?)?;
                    let candidates = header["candidates"]
                        .as_u64()
                        .ok_or("missing candidate count")?;
                    let mut ids = vec![];
                    for line in lines {
                        let row: Value = serde_json::from_str(line)?;
                        if row["dataset"] != dataset {
                            return Err("hit belongs to another dataset".into());
                        }
                        let key = if matches!(probe.expect, Expect::SourceIds(_)) {
                            "source_id"
                        } else {
                            "representation_id"
                        };
                        ids.push(
                            row[key]
                                .as_str()
                                .ok_or("missing stable identity")?
                                .to_owned(),
                        );
                    }
                    let hits = ids.len() as u64;
                    if header["returned"] != hits
                        || hits > candidates
                        || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
                    {
                        return Err("inconsistent named-places reply".into());
                    }
                    match &probe.expect {
                        Expect::Ids(expected) => ids == *expected,
                        Expect::SourceIds(expected) => ids == *expected && candidates == hits,
                        _ => {
                            sample = Some((hits, candidates));
                            true
                        }
                    }
                }
            };
            if !valid {
                return Err(format!("profile failed: {:?}: {stderr}", probe.args).into());
            }
            answers.push(json!({"status":result.status.code(), "stdout":stdout, "stderr":stderr}));
        }
        Ok(Value::Array(answers))
    }
}
