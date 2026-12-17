#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    OnDemand,
    Continuous { generation: u64 },
    Commit { sha: String },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    pub source: Source,
    pub program: String,
    pub args: Vec<String>,
    pub background: bool,
}

impl Job {
    pub(crate) fn priority(&self) -> usize {
        if self.background {
            return 3;
        }
        match self.source {
            Source::OnDemand => 0,
            Source::Continuous { .. } => 1,
            Source::Commit { .. } => 2,
        }
    }
}
