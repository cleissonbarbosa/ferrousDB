//! In which order the tables of a `SELECT` are put together.
//!
//! What a join costs depends on it far more than on anything else: in
//! `FROM a, b, c WHERE a.x = c.x AND b.y = c.y`, `a` with `b` is every pair of
//! their rows. The rows, and the order that they come in, are those of the
//! `FROM` as it is written whatever the order here: who puts them together in
//! another order sorts them by it afterwards.

/// The most tables that are ordered. With more they are taken as written.
pub(crate) const MOST: usize = 64;

/// What looking a value up in an index costs, next to reading a row after
/// another one.
pub(crate) const PROBE: f64 = 6.0;
/// And each of the rows that are found, which are read one by one.
pub(crate) const FOUND: f64 = 5.0;
/// What sorting a row costs, when they were not put together as written.
const SORTED: f64 = 1.5;
/// How many rows putting one in a table of them by their values costs.
const HASHED: f64 = 1.5;
/// How much less another order has to cost than that of the `FROM`, in which
/// the rows are not to be sorted afterwards.
const WORTH_IT: f64 = 0.7;

/// What is known of one of the tables.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// How many rows it has.
    pub(crate) rows: f64,
    /// How many of them what is said of it alone leaves.
    pub(crate) kept: f64,
    /// How many are read to find those: fewer than all with an index.
    pub(crate) read: f64,
    /// The tables that have to come before it, a bit for each: those that the
    /// `ON` of a `LEFT JOIN` names, for the table that it joins.
    pub(crate) after: u64,
    /// Whether it is joined with `LEFT JOIN`, and so is never the first.
    pub(crate) optional: bool,
}

/// An `=` between what is of one table and what is of another.
#[derive(Debug, Clone)]
pub(crate) struct Link {
    pub(crate) ends: [End; 2],
}

#[derive(Debug, Clone)]
pub(crate) struct End {
    /// Which table it is of.
    pub(crate) table: usize,
    /// How many rows of the table have each value: 1 in a key.
    pub(crate) each: f64,
    /// Whether they are found with an index.
    pub(crate) indexed: bool,
}

/// The order that costs the least of those that are looked at, as the
/// positions of the tables in the `FROM`. It is that of the `FROM` unless
/// another costs much less.
///
/// From each of the tables that may be the first, the next one is always the
/// one that leaves the fewest rows for the least work.
pub(crate) fn order(nodes: &[Node], links: &[Link]) -> Vec<usize> {
    let written: Vec<usize> = (0..nodes.len()).collect();
    if nodes.len() < 2 || nodes.len() > MOST {
        return written;
    }
    let mut firsts: Vec<usize> = (written.iter().copied())
        .filter(|&at| !nodes[at].optional && nodes[at].after == 0)
        .collect();
    // With many tables only those with the fewest rows are tried.
    if nodes.len() > 8 {
        firsts.sort_by(|&one, &other| nodes[one].kept.total_cmp(&nodes[other].kept));
        firsts.truncate(4);
    }
    // That they are written in may not be one of those they can be read in.
    let mut before = 0;
    let can_be_read = written.iter().all(|&at| {
        let is_after = nodes[at].after & !before == 0;
        before |= 1 << at;
        is_after
    });
    let as_written = match can_be_read {
        true => cost_of(nodes, links, &written) * WORTH_IT,
        false => f64::INFINITY,
    };
    let mut best = (as_written, None);
    for first in firsts {
        let Some((cost, order)) = from(nodes, links, first, best.0) else {
            continue;
        };
        let is_only = best.1.is_none() && !can_be_read;
        if (cost < best.0 || is_only) && order != written {
            best = (cost, Some(order));
        }
    }
    best.1.unwrap_or(written)
}

/// What it costs to put the tables together in an order.
fn cost_of(nodes: &[Node], links: &[Link], order: &[usize]) -> f64 {
    let mut so_far = SoFar::default();
    for &at in order {
        so_far.add(nodes, links, at);
    }
    so_far.cost
}

/// What it costs to put the tables together in an order, and about how many
/// rows there are with each of them.
pub(crate) fn told(nodes: &[Node], links: &[Link], order: &[usize]) -> (f64, Vec<f64>) {
    let mut so_far = SoFar::default();
    let rows = order.iter().map(|&at| {
        so_far.add(nodes, links, at);
        so_far.rows
    });
    let rows = rows.collect();
    (so_far.cost, rows)
}

/// The order that costs the least of those that start with a table.
pub(crate) fn starting_with(nodes: &[Node], links: &[Link], first: usize) -> Option<Vec<usize>> {
    from(nodes, links, first, f64::INFINITY).map(|(_, order)| order)
}

/// The order that starts with a table, unless it costs more than `most`.
fn from(nodes: &[Node], links: &[Link], first: usize, most: f64) -> Option<(f64, Vec<usize>)> {
    let mut so_far = SoFar::default();
    so_far.add(nodes, links, first);
    let mut order = Vec::with_capacity(nodes.len());
    order.push(first);
    while order.len() < nodes.len() {
        let next = (0..nodes.len())
            .filter(|&at| so_far.has & (1 << at) == 0 && nodes[at].after & !so_far.has == 0)
            .map(|at| {
                let (cost, rows, linked) = so_far.with(nodes, links, at);
                (!linked && nodes[at].kept > 1.0, cost + rows, at)
            })
            // One that is equal to nothing so far comes last, if it has more
            // than a row: every row goes with all of its.
            .min_by(|one, other| one.0.cmp(&other.0).then(one.1.total_cmp(&other.1)))?
            .2;
        so_far.add(nodes, links, next);
        order.push(next);
        if so_far.cost > most {
            return None;
        }
    }
    Some((so_far.cost + so_far.rows * SORTED, order))
}

/// The tables that are together so far.
#[derive(Debug, Default)]
struct SoFar {
    /// Which they are, a bit for each.
    has: u64,
    rows: f64,
    cost: f64,
}

impl SoFar {
    /// What one more costs, how many rows there are with it, and whether
    /// anything of it is equal to what is there.
    fn with(&self, nodes: &[Node], links: &[Link], at: usize) -> (f64, f64, bool) {
        let node = &nodes[at];
        if self.has == 0 {
            return (node.read, node.kept, true);
        }
        let all = node.rows.max(1.0);
        // How many of its rows go with each of those so far, and how many an
        // index finds of them.
        let (mut each, mut found) = (node.rows, None::<f64>);
        let mut linked = false;
        for link in links {
            let [one, other] = &link.ends;
            let end = match at {
                _ if one.table == at && self.has & (1 << other.table) != 0 => one,
                _ if other.table == at && self.has & (1 << one.table) != 0 => other,
                _ => continue,
            };
            linked = true;
            each *= (end.each / all).min(1.0);
            if end.indexed {
                found = Some(found.map_or(end.each, |found| found.min(end.each)));
            }
        }
        let goes_on = each * (node.kept / all).min(1.0);
        let rows = match node.optional {
            true => self.rows * goes_on.max(1.0),
            false => self.rows * goes_on,
        };
        let by_reading = node.read
            + match linked {
                true => node.kept * (HASHED - 1.0) + self.rows,
                false => self.rows * node.kept,
            };
        let by_index = found.map(|found| self.rows * (PROBE + FOUND * found));
        let cost = by_index.map_or(by_reading, |by_index| by_index.min(by_reading));
        (cost, rows, linked)
    }

    fn add(&mut self, nodes: &[Node], links: &[Link], at: usize) {
        let (cost, rows, _) = self.with(nodes, links, at);
        self.cost += cost + rows;
        self.rows = rows;
        self.has |= 1 << at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: f64, kept: f64) -> Node {
        Node {
            rows,
            kept,
            read: rows,
            after: 0,
            optional: false,
        }
    }

    /// An `=` between a column of `one`, which has as many rows for each value
    /// as it says, and the key of `key`.
    fn to_key(one: (usize, f64), key: usize) -> Link {
        Link {
            ends: [
                End {
                    table: one.0,
                    each: one.1,
                    indexed: true,
                },
                End {
                    table: key,
                    each: 1.0,
                    indexed: true,
                },
            ],
        }
    }

    #[test]
    fn tables_that_are_joined_as_written_stay_so() {
        // orders, customers, cities: each to the key of the next.
        let nodes = [table(1e4, 1e4), table(1e3, 1e3), table(50.0, 50.0)];
        let links = [to_key((0, 10.0), 1), to_key((1, 20.0), 2)];
        assert_eq!(order(&nodes, &links), [0, 1, 2]);
        assert_eq!(order(&nodes[..1], &[]), [0]);
        assert_eq!(order(&[], &[]), [0; 0]);
    }

    #[test]
    fn two_that_have_nothing_to_do_with_each_other_are_not_put_together_first() {
        // a and b are both joined with c, the last.
        let nodes = [table(1e3, 1e3), table(1e3, 1e3), table(1e4, 1e4)];
        let links = [to_key((2, 10.0), 0), to_key((2, 10.0), 1)];
        let order = order(&nodes, &links);
        assert_ne!(order[..2], [0, 1]);
        assert_ne!(order[..2], [1, 0]);
    }

    #[test]
    fn it_starts_from_the_one_with_the_fewest_rows_left() {
        // cities, customers, orders, and one order is asked for by its key.
        let mut nodes = [table(50.0, 50.0), table(1e3, 1e3), table(1e4, 1.0)];
        nodes[2].read = 1.0;
        let links = [to_key((1, 20.0), 0), to_key((2, 10.0), 1)];
        assert_eq!(order(&nodes, &links), [2, 1, 0]);
    }

    #[test]
    fn a_long_chain_written_in_any_order_never_goes_through_all_the_pairs() {
        // Table i is joined with the key of the one that follows it in the
        // chain, and they are written with a step of 23 between them.
        for count in [5usize, 16, 64] {
            let place = |at: usize| at * 23 % count;
            let mut nodes = vec![table(10.0, 10.0); count];
            nodes[place(0)].kept = 1.0;
            let links: Vec<Link> = (1..count)
                .map(|at| to_key((place(at - 1), 1.0), place(at)))
                .collect();
            let order = order(&nodes, &links);
            let mut all = order.clone();
            all.sort_unstable();
            assert_eq!(all, (0..count).collect::<Vec<_>>());
            for (at, one) in order.iter().enumerate().skip(1) {
                let is_linked = links.iter().any(|link| {
                    let [a, b] = [link.ends[0].table, link.ends[1].table];
                    (a == *one && order[..at].contains(&b))
                        || (b == *one && order[..at].contains(&a))
                });
                assert!(is_linked, "{count}: {order:?}");
            }
        }
    }

    #[test]
    fn one_of_a_left_join_is_never_before_what_its_on_names() {
        // a LEFT JOIN b ON b.x = a.x, c: c has one row.
        let mut nodes = [table(1e4, 1e4), table(1e2, 1e2), table(1.0, 1.0)];
        nodes[1].optional = true;
        nodes[1].after = 1;
        let links = [to_key((0, 100.0), 1), to_key((0, 10.0), 2)];
        let order = order(&nodes, &links);
        let place = |table| order.iter().position(|one| *one == table).unwrap();
        assert!(place(0) < place(1), "{order:?}");
        assert_ne!(order[0], 1);
    }

    #[test]
    fn one_that_has_to_come_after_another_does_also_where_it_is_written_first() {
        let mut nodes = [table(1.0, 1.0), table(1e2, 1e2), table(1e5, 1e5)];
        (nodes[0].after, nodes[1].after) = (4, 4);
        let links = [to_key((2, 10.0), 0), to_key((2, 10.0), 1)];
        assert_eq!(order(&nodes, &links)[0], 2);
        // Nor do the others if it costs more than can be told.
        let mut nodes = [(); 3].map(|()| table(f64::MAX, f64::MAX));
        (nodes[0].after, nodes[1].after) = (4, 4);
        assert_eq!(order(&nodes, &[])[0], 2);
    }

    #[test]
    fn too_many_tables_are_taken_as_written() {
        let nodes = vec![table(10.0, 10.0); MOST + 1];
        assert_eq!(order(&nodes, &[]), (0..=MOST).collect::<Vec<_>>());
    }
}
