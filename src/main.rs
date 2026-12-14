#[cfg(not(windows))]
compile_error!("ondisk supports Windows only for now");

mod classify;
mod exec;
mod path;
mod pipeline;
mod source;
mod sys;

fn main() {}
