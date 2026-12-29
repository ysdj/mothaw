const LINE_LIMIT: usize = 16777216;
fn result_budget(limit:usize,envelope:usize)->usize { limit.saturating_sub(envelope).saturating_add(1) }
