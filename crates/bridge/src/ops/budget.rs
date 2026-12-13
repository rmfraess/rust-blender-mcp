//! Reply budgets: how many rows of a long listing fit in one reply, and the
//! line that tells the caller how to get the rest.

/// Bytes of rows (text and structured data together) one listing reply may
/// carry, about 25k tokens. A caller's smaller limit still applies.
pub const REPLY_BYTES: usize = 100_000;

/// Counts the bytes of the rows added to a reply.
pub struct Budget {
    limit: usize,
    used: usize,
    full: bool,
}

impl Budget {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            full: false,
        }
    }

    /// Takes a row of `bytes` when it fits; once a row does not fit, none
    /// does. A row larger than the whole budget never fits: put a short
    /// record of it in its place (see [`Budget::too_big`] and [`left_out`])
    /// so the page stays bounded and still moves on.
    pub fn take(&mut self, bytes: usize) -> bool {
        if self.full || self.used + bytes > self.limit {
            self.full = true;
            return false;
        }
        self.used += bytes;
        true
    }

    /// True when a row of `bytes` could not fit even on an empty page.
    pub fn too_big(&self, bytes: usize) -> bool {
        bytes > self.limit
    }

    /// True once a row was refused.
    pub fn full(&self) -> bool {
        self.full
    }
}

/// What a row too big for any page says in its place, e.g. "(row left
/// out: 2.1 MB, over the 100 KB reply limit)".
pub fn left_out(bytes: usize) -> String {
    let size = if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else {
        format!("{} KB", bytes.div_ceil(1000))
    };
    format!(
        "(row left out: {size}, over the {} KB reply limit)",
        REPLY_BYTES / 1000
    )
}

/// The closing line of a page that leaves rows out, e.g.
/// "... 900 more: 100 of 1000 shown; next offset=100", None when the page
/// reaches the end. `budget` says the reply size cut the page short.
pub fn more_line(total: usize, offset: usize, shown: usize, budget: bool) -> Option<String> {
    let end = offset.saturating_add(shown);
    if end >= total {
        return None;
    }
    Some(format!(
        "... {} more: {shown} of {total} shown{}; next offset={end}",
        total - end,
        if budget {
            format!(" (the reply reached its {} KB limit)", REPLY_BYTES / 1000)
        } else {
            String::new()
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_stop_at_the_budget() {
        let mut b = Budget::new(100);
        assert!(b.take(40));
        assert!(b.take(60));
        assert!(!b.take(1));
        assert!(b.full());
    }

    #[test]
    fn a_row_larger_than_the_budget_never_fits() {
        // Not even first on an empty page: the caller puts a short record
        // in its place, so one huge row cannot blow the reply up.
        let mut b = Budget::new(10);
        assert!(b.too_big(500));
        assert!(!b.too_big(10));
        assert!(!b.take(500));
        assert!(b.full());
        let mut b = Budget::new(10);
        assert!(b.take(10), "a row of exactly the budget fits");
    }

    #[test]
    fn the_left_out_record_names_the_size() {
        assert_eq!(
            left_out(2_100_000),
            "(row left out: 2.1 MB, over the 100 KB reply limit)"
        );
        assert_eq!(
            left_out(100_001),
            "(row left out: 101 KB, over the 100 KB reply limit)"
        );
    }

    #[test]
    fn a_refused_row_ends_the_page() {
        // A smaller row after a refused one must not slip in: rows stay contiguous.
        let mut b = Budget::new(100);
        assert!(b.take(90));
        assert!(!b.take(20));
        assert!(!b.take(5));
    }

    #[test]
    fn under_the_budget_nothing_is_full() {
        let mut b = Budget::new(REPLY_BYTES);
        for _ in 0..10 {
            assert!(b.take(100));
        }
        assert!(!b.full());
    }

    #[test]
    fn the_more_line_names_the_next_offset() {
        assert_eq!(more_line(10, 0, 10, false), None);
        assert_eq!(more_line(10, 5, 5, true), None);
        assert_eq!(
            more_line(1000, 0, 100, false).unwrap(),
            "... 900 more: 100 of 1000 shown; next offset=100"
        );
        let cut = more_line(25_000, 200, 450, true).unwrap();
        assert!(cut.starts_with(
            "... 24350 more: 450 of 25000 shown (the reply reached its 100 KB limit)"
        ));
        assert!(cut.ends_with("next offset=650"));
    }
}
