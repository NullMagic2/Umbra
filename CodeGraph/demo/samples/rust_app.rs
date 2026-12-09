mod rust_helpers;
use rust_helpers::double;

static RUNS: usize = 0;

trait Describe {
    fn describe(&self) -> String;
}

struct Job {
    value: i32,
}

impl Describe for Job {
    fn describe(&self) -> String {
        let doubled = double(self.value);
        format!("job={doubled}")
    }
}

fn run(job: &Job) -> String {
    let description = job.describe();
    description
}
