# Third-party notices

## xrpld (rippled)

Source: https://github.com/XRPLF/rippled

This repository contains work derived from xrpld, the XRP Ledger's reference server, by the XRP Ledger
developers (the people named in the notice below and the project's contributors):

- `proto/xrpl.proto`: the peer protocol's message definitions, taken from rippled.
- `crates/xrpl-ledger`: the transaction rules, number arithmetic, payment engine and invariant checks were written by
  following rippled's C++ code, in places function for function.
- `crates/xrpl-node`: the peer protocol, consensus and amendment handling follow rippled's behaviour.
- `ffi/`: C++ glue written against rippled's headers. With the optional `ffi` feature, the build links its library,
  `libxrpl`.

rippled is licensed under the ISC License:

```
ISC License

Copyright (c) 2011, Arthur Britto, David Schwartz, Jed McCaleb, Vinnie Falco, Bob Way, Eric Lombrozo, Nikolaos D. Bougalis, Howard Hinnant.
Copyright (c) 2012-present, the XRP Ledger developers.

Permission to use, copy, modify, and distribute this software for any
purpose with or without fee is hereby granted, provided that the above
copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
```

## Rust packages

The Rust packages this project uses are downloaded by Cargo and are not part of this repository. Each comes with its own
license; `cargo metadata` lists them. RocksDB, used for storage, arrives the same way.
