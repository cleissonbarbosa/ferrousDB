//! The tables and what points to what, and where each table goes in a
//! drawing of them.

use std::collections::{BTreeMap, HashMap};

use ferrous_db::{Constraint, FerrousDB};

/// Columns of a table that are drawn. The others are only counted.
pub const MOST_LINES: usize = 16;

/// A place or a size in the drawing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Spot {
    pub x: f32,
    pub y: f32,
}

impl Spot {
    pub fn new(x: f32, y: f32) -> Self {
        Spot { x, y }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub name: String,
    pub data_type: String,
    pub primary: bool,
    pub foreign: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableBox {
    pub name: String,
    pub lines: Vec<Line>,
}

impl TableBox {
    /// Lines that are drawn, with the one that counts the others.
    pub fn drawn(&self) -> usize {
        self.lines.len().min(MOST_LINES + 1)
    }

    /// The drawn line a column is in.
    pub fn line_of(&self, column: usize) -> usize {
        if self.lines.len() > MOST_LINES + 1 {
            column.min(MOST_LINES)
        } else {
            column
        }
    }

    /// How many columns are only counted.
    pub fn hidden(&self) -> usize {
        match self.lines.len() {
            n if n > MOST_LINES + 1 => n - MOST_LINES,
            _ => 0,
        }
    }
}

/// A foreign key: a column of a table that points to one of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    /// Positions of the table and of the column.
    pub from: (usize, usize),
    pub to: (usize, usize),
    /// Whether many rows can point to the same one.
    pub many: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diagram {
    /// In the order of their names.
    pub tables: Vec<TableBox>,
    pub links: Vec<Link>,
}

impl Diagram {
    pub fn of(db: &FerrousDB) -> Self {
        let mut names: Vec<&String> = db.tables.keys().collect();
        names.sort_by_key(|name| (name.to_lowercase(), *name));
        let position: HashMap<&str, usize> = (names.iter().enumerate())
            .map(|(at, name)| (name.as_str(), at))
            .collect();
        let mut diagram = Diagram::default();
        for (table, name) in names.iter().enumerate() {
            let schema = &db.tables[*name].schema;
            let mut lines = Vec::with_capacity(schema.len());
            for (at, column) in schema.iter().enumerate() {
                let has = |one: &Constraint| column.constraints.contains(one);
                let primary = has(&Constraint::PrimaryKey);
                let mut foreign = false;
                for constraint in &column.constraints {
                    let Constraint::ForeignKey {
                        ref_table,
                        ref_column,
                    } = constraint
                    else {
                        continue;
                    };
                    foreign = true;
                    let Some(&parent) = position.get(ref_table.as_str()) else {
                        continue;
                    };
                    let to = &db.tables[ref_table].schema;
                    if let Some(to) = to.iter().position(|one| one.name == *ref_column) {
                        diagram.links.push(Link {
                            from: (table, at),
                            to: (parent, to),
                            many: !primary && !has(&Constraint::Unique),
                        });
                    }
                }
                lines.push(Line {
                    name: column.name.clone(),
                    data_type: column.data_type.clone(),
                    primary,
                    foreign,
                });
            }
            diagram.tables.push(TableBox {
                name: name.to_string(),
                lines,
            });
        }
        diagram
    }

    pub fn position(&self, name: &str) -> Option<usize> {
        self.tables.iter().position(|table| table.name == name)
    }
}

/// Room between tables, across and down.
const ACROSS: f32 = 96.0;
const DOWN: f32 = 32.0;
/// Tables without links in a row of them.
const ALONE: usize = 4;

/// Where each table goes, from the sizes they have: what is pointed to on the
/// left of what points to it, and the tables that have no links below.
pub fn arrange(sizes: &[Spot], links: &[Link]) -> Vec<Spot> {
    let mut places = vec![Spot::default(); sizes.len()];
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); sizes.len()];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); sizes.len()];
    for link in links {
        let (child, parent) = (link.from.0, link.to.0);
        if child != parent && !parents[child].contains(&parent) {
            parents[child].push(parent);
            children[parent].push(child);
        }
    }
    let groups = groups(&parents, &children);
    let (linked, alone): (Vec<_>, Vec<_>) = groups.into_iter().partition(|group| group.len() > 1);

    let mut top = 0.0;
    for group in linked {
        let layers = layers(&group, &parents, &children);
        let heights: Vec<f32> = (layers.iter())
            .map(|layer| {
                let boxes: f32 = layer.iter().map(|&at| sizes[at].y + DOWN).sum();
                boxes - DOWN
            })
            .collect();
        let tallest = heights.iter().copied().fold(0.0, f32::max);
        let mut left = 0.0;
        for (layer, height) in layers.iter().zip(heights) {
            let mut y = top + (tallest - height) / 2.0;
            let mut widest: f32 = 0.0;
            for &at in layer {
                places[at] = Spot::new(left, y);
                y += sizes[at].y + DOWN;
                widest = widest.max(sizes[at].x);
            }
            left += widest + ACROSS;
        }
        top += tallest + 2.0 * DOWN;
    }

    let alone: Vec<usize> = alone.into_iter().flatten().collect();
    for row in alone.chunks(ALONE) {
        let mut left = 0.0;
        let mut tallest: f32 = 0.0;
        for &at in row {
            places[at] = Spot::new(left, top);
            left += sizes[at].x + DOWN;
            tallest = tallest.max(sizes[at].y);
        }
        top += tallest + DOWN;
    }
    places
        .iter()
        .map(|at| Spot::new(at.x.round(), at.y.round()))
        .collect()
}

/// The tables that are linked to one another, the largest group first.
fn groups(parents: &[Vec<usize>], children: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut group_of: Vec<Option<usize>> = vec![None; parents.len()];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for start in 0..parents.len() {
        if group_of[start].is_some() {
            continue;
        }
        let group = groups.len();
        let mut members = Vec::new();
        let mut waiting = vec![start];
        group_of[start] = Some(group);
        while let Some(at) = waiting.pop() {
            members.push(at);
            for &next in parents[at].iter().chain(&children[at]) {
                if group_of[next].is_none() {
                    group_of[next] = Some(group);
                    waiting.push(next);
                }
            }
        }
        members.sort_unstable();
        groups.push(members);
    }
    groups.sort_by_key(|group| std::cmp::Reverse(group.len()));
    groups
}

/// The tables of a group in layers, each one after all it points to.
fn layers(group: &[usize], parents: &[Vec<usize>], children: &[Vec<usize>]) -> Vec<Vec<usize>> {
    // Tables that point to one another in a circle have no such order: the
    // circle is cut where it was entered.
    let mut layer: BTreeMap<usize, usize> = BTreeMap::new();
    let mut entered: Vec<bool> = vec![false; parents.len()];
    for &start in group {
        let mut path: Vec<(usize, usize)> = vec![(start, 0)];
        if layer.contains_key(&start) {
            continue;
        }
        entered[start] = true;
        while let Some(&mut (at, ref mut next)) = path.last_mut() {
            if let Some(&parent) = parents[at].get(*next) {
                *next += 1;
                if !entered[parent] {
                    entered[parent] = true;
                    path.push((parent, 0));
                }
                continue;
            }
            let after = parents[at].iter().filter_map(|parent| layer.get(parent));
            let mine = after.max().map_or(0, |last| last + 1);
            layer.insert(at, mine);
            path.pop();
        }
    }
    // What is pointed to goes as close as it can to what points to it, so few
    // links pass by other tables.
    let mut later: Vec<usize> = group.to_vec();
    later.sort_by_key(|at| std::cmp::Reverse(layer[at]));
    for at in later {
        let after = children[at].iter().filter_map(|child| layer.get(child));
        let closest = after.filter(|child| **child > layer[&at]).min();
        if let Some(&closest) = closest {
            layer.insert(at, closest - 1);
        }
    }
    let first = layer.values().min().copied().unwrap_or(0);
    for of in layer.values_mut() {
        *of -= first;
    }
    let count = layer.values().max().map_or(0, |last| last + 1);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (&at, &of) in &layer {
        layers[of].push(at);
    }
    // Each table close to the ones it is linked to.
    for _ in 0..3 {
        for of in 1..layers.len() {
            let before = layers[of - 1].clone();
            order_by(&mut layers[of], &before, parents);
        }
        for of in (0..layers.len().saturating_sub(1)).rev() {
            let after = layers[of + 1].clone();
            order_by(&mut layers[of], &after, children);
        }
    }
    layers
}

/// Sorts a layer by where the linked tables are in the one beside it.
fn order_by(layer: &mut [usize], beside: &[usize], links: &[Vec<usize>]) {
    let place: HashMap<usize, usize> = beside
        .iter()
        .enumerate()
        .map(|(at, &one)| (one, at))
        .collect();
    let middle = |at: &usize| -> Option<f32> {
        let linked: Vec<f32> = (links[*at].iter())
            .filter_map(|other| place.get(other).map(|&at| at as f32))
            .collect();
        (!linked.is_empty()).then(|| linked.iter().sum::<f32>() / linked.len() as f32)
    };
    // One without links there stays about where it was.
    let mut keyed: Vec<(f32, usize)> = (layer.iter().enumerate())
        .map(|(index, at)| (middle(at).unwrap_or(index as f32), *at))
        .collect();
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (slot, (_, at)) in layer.iter_mut().zip(keyed) {
        *slot = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(from: usize, to: usize) -> Link {
        Link {
            from: (from, 0),
            to: (to, 0),
            many: true,
        }
    }

    fn sizes(count: usize) -> Vec<Spot> {
        (0..count)
            .map(|at| {
                Spot::new(
                    150.0 + (at % 3) as f32 * 40.0,
                    60.0 + (at % 5) as f32 * 44.0,
                )
            })
            .collect()
    }

    fn overlap(places: &[Spot], sizes: &[Spot]) -> Option<(usize, usize)> {
        for a in 0..places.len() {
            for b in a + 1..places.len() {
                let apart = places[a].x + sizes[a].x <= places[b].x
                    || places[b].x + sizes[b].x <= places[a].x
                    || places[a].y + sizes[a].y <= places[b].y
                    || places[b].y + sizes[b].y <= places[a].y;
                if !apart {
                    return Some((a, b));
                }
            }
        }
        None
    }

    #[test]
    fn what_is_pointed_to_is_on_the_left() {
        let sizes = sizes(6);
        let links = [link(1, 0), link(2, 1), link(3, 1), link(3, 0), link(3, 3)];
        let places = arrange(&sizes, &links);
        assert_eq!(overlap(&places, &sizes), None);
        for link in links.iter().filter(|link| link.from.0 != link.to.0) {
            assert!(places[link.to.0].x < places[link.from.0].x, "{link:?}");
        }
        // A table is in the column before the one that points to it.
        let chain = [link(1, 0), link(2, 1), link(2, 3)];
        let places = arrange(&sizes[..4], &chain);
        assert_eq!(places[3].x, places[1].x);
        let places = arrange(&sizes, &links);
        // The two without links are below all the others.
        for alone in [4, 5] {
            for other in 0..4 {
                assert!(places[alone].y >= places[other].y + sizes[other].y);
            }
        }
    }

    #[test]
    fn nothing_is_drawn_over_something_else() {
        let mut seed = 7_u64;
        let mut below = |most: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % most as u64) as usize
        };
        for _ in 0..200 {
            let count = 1 + below(30);
            let sizes = sizes(count);
            let links: Vec<Link> = (0..below(40))
                .map(|_| link(below(count), below(count)))
                .collect();
            let places = arrange(&sizes, &links);
            assert_eq!(overlap(&places, &sizes), None, "{links:?}");
            assert_eq!(places, arrange(&sizes, &links), "always the same");
            assert!(places.iter().all(|at| at.x >= 0.0 && at.y >= 0.0));
        }
        assert!(arrange(&[], &[]).is_empty());
    }

    #[test]
    fn tables_that_point_to_one_another_have_a_place() {
        let sizes = sizes(3);
        let places = arrange(&sizes, &[link(0, 1), link(1, 2), link(2, 0)]);
        assert_eq!(overlap(&places, &sizes), None);
        let long: Vec<Link> = (1..2_000).map(|at| link(at, at - 1)).collect();
        assert_eq!(arrange(&super::tests::sizes(2_000), &long).len(), 2_000);
    }

    #[test]
    fn a_diagram_has_the_tables_and_their_keys() {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE cidades (id INT PRIMARY KEY)",
            "CREATE TABLE Bairros (id INT PRIMARY KEY REFERENCES cidades (id), de INT REFERENCES cidades (id))",
            "CREATE TABLE a (x INT)",
        ] {
            db.execute(statement).unwrap();
        }
        let diagram = Diagram::of(&db);
        let names: Vec<&str> = (diagram.tables.iter())
            .map(|one| one.name.as_str())
            .collect();
        assert_eq!(names, ["a", "Bairros", "cidades"]);
        assert_eq!(
            diagram.links,
            [
                Link {
                    from: (1, 0),
                    to: (2, 0),
                    many: false
                },
                Link {
                    from: (1, 1),
                    to: (2, 0),
                    many: true
                },
            ]
        );
        assert!(diagram.tables[1].lines[0].primary && diagram.tables[1].lines[1].foreign);
        assert_eq!(diagram.position("cidades"), Some(2));
    }

    #[test]
    fn a_long_table_is_cut_where_that_saves_lines() {
        let table = |count: usize| TableBox {
            name: String::new(),
            lines: (0..count)
                .map(|_| Line {
                    name: String::new(),
                    data_type: String::new(),
                    primary: false,
                    foreign: false,
                })
                .collect(),
        };
        for (count, drawn, hidden) in [
            (1, 1, 0),
            (16, 16, 0),
            (17, 17, 0),
            (18, 17, 2),
            (99, 17, 83),
        ] {
            assert_eq!(
                (table(count).drawn(), table(count).hidden()),
                (drawn, hidden)
            );
            assert!(table(count).line_of(count - 1) < drawn);
        }
    }
}
