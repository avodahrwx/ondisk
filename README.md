# ondisk

Filters a list of paths down to the files whose data is actually on the local disk, so the next
tool never reads a cloud placeholder and triggers a download. Works after any tool that prints
paths (fd, `rg --files`, Everything's `es`, `git ls-files`).

```powershell
fd -e jpg . ~\Pictures | ondisk -X magick mogrify -resize 50% {}
```

Windows only for now (OneDrive, iCloud, Dropbox and other Cloud Files providers).

## Install

```powershell
cargo install --git https://github.com/avodahrwx/ondisk
```

## Use

```powershell
fd -e jpg . ~\Pictures | ondisk -X magick mogrify -resize 50% {}
rg --files -g '*.md' ~ | ondisk -X rg -n TODO
ondisk -v -- fd . ~\OneDrive            # what is cloud-only?
```

`ondisk --help` lists every option. Sync folders are found in the registry
(OneDrive, iCloud, Dropbox and other Cloud Files providers); add others with
`--sync-root <path>`. Design and limits: [docs/spec.md](docs/spec.md).
Benchmarks: [docs/benchmarks.md](docs/benchmarks.md).

### Running commands

Paths are passed to the command as separate arguments, never through a shell. If you name
`cmd /c` yourself, cmd.exe parses the line again, so file names containing `& | < > ^ %` are
interpreted. Batch files (`.bat`, `.cmd`) given as the program get Rust's escaping.

A file name that starts with `-` can be read as an option by the program. Put `--` before `{}`
when the program supports it. fd has the same behavior.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
