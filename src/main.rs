#[cfg(not(windows))]
compile_error!("ondisk supports Windows only for now");

mod classify;
mod path;
mod source;
mod sys;

fn main() {}
