# ondisk

Filters a list of paths down to the files whose data is actually on the local disk, so the next
tool never reads a cloud placeholder and triggers a download. Works after any tool that prints
paths (fd, `rg --files`, Everything's `es`, `git ls-files`).

```powershell
fd -e jpg . ~\Pictures | ondisk -X magick mogrify -resize 50% {}
```

Windows only for now (OneDrive, iCloud, Dropbox and other Cloud Files providers).

Status: design. Nothing is built yet; see [docs/spec.md](docs/spec.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
