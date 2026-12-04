# redblue

Self-sealing files.

redblue is a general file sealing library. It seals a file by adding a
64-byte trailer to its end. The trailer holds a BLAKE3 digest of every byte
before it. Later, anyone can check that the file is still exactly what was
sealed, using nothing but the file.

On top of that, redblue offers crates for specific storage systems. They
keep the seal in step with the files the storage system writes. The first
one we're planning is for [redb](https://github.com/cberner/redb).

The trailer is called the **LUE**, short for *Lock-Up Epilogue*. A sealed
redb file is a redb plus a LUE.

> **Status:** design stage. Nothing is implemented yet. The API below is a
> sketch and will change. See the design in
> [#1](https://github.com/lambdanature/redblue/issues/1).

## Why

Archived files rot: bits flip, copies get cut short, disks fail. Many
formats check parts of themselves, but nothing checks the file as a whole.
redblue adds one end-to-end check over every byte, and keeps it inside the
file so it can't get lost.

A seal is:

- **Embedded.** The digest lives in the file, not in a sidecar file or a
  catalog that can go missing.
- **Cryptographic.** BLAKE3 catches any change, in any number of bits.
- **Self-invalidating.** A storage system integration removes the seal
  before the first write lands, so an old digest is never mistaken for a
  current one.

**It detects corruption, not tampering.** Anyone who can change the file can
also rewrite the digest.

## Crates

| Crate | For | What it does |
| --- | --- | --- |
| `redblue` | Any file | `seal`, `verify` and `unseal` on a path or an open file |
| redb integration (planned) | redb databases | A redb `StorageBackend` that hides the seal from redb, drops it on write and can reseal on close |

The core crate knows nothing about any storage system. Integrations are
built on it, so users who only need file sealing don't pull in redb or any
other dependency.

## Sealing any file

```rust
redblue::seal("backup.tar")?;      // hash, append the LUE, fsync

match redblue::verify("backup.tar")? {
    Status::Valid     => redblue::unseal("backup.tar")?,  // back to the original bytes
    Status::Corrupt   => { /* fetch another copy */ }
    Status::NotSealed => { /* never sealed, or changed since */ }
}
```

- **Seal:** hash the file plus the pre-UUID, append the LUE, fsync.
- **Verify:** if the last 64 bytes aren't a LUE, report "not sealed".
  Otherwise compare the stored digest with a fresh one: "valid" or
  "corrupt".
- **Unseal:** cut off the last 64 bytes.

Without an integration, nothing removes the seal when another program
changes the file, so unseal before you edit. Programs that read a sealed
file also see 64 extra bytes at the end; some formats tolerate that,
others don't.

## Trailer format

64 bytes at the end of the file:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 16 | Pre-UUID `f42a1511-f45e-4172-ba68-335984a5cf44` |
| 16 | 32 | BLAKE3 digest of all preceding bytes, pre-UUID included |
| 48 | 16 | Post-UUID `a5a6b59f-bb54-460e-9d4c-950e49076d4c` |

The two UUIDs mark the trailer and also name the format and hash
algorithm, so there are no separate version fields. UUIDs are stored as
their 16 raw bytes. (The UUID values are still proposals.)

### Check a seal without redblue

The BLAKE3 hash of the file without its last 48 bytes must equal the
32 bytes just before the final 16. With GNU coreutils and `b3sum`:

```sh
head -c -48 data.redb | b3sum --no-names            # computed digest
tail -c 48 data.redb | head -c 32 | xxd -p -c 32    # stored digest
```

## redb integration (planned)

The redb crate sits between redb and the file as a `StorageBackend`,
passed to `Builder::create_with_backend`. redb never sees the trailer.
There is no fork of redb and no change to its file format.

- **Reading:** the backend reports the file's length without the trailer,
  so redb sees exactly the bytes it wrote. A read-only backend never writes,
  so the seal stays in place.
- **Writing:** on the first write to a sealed file, the backend cuts off the
  trailer, then passes the write on. If the process crashes in between, the
  file is left unsealed and unchanged.
- **Sealing:** either an explicit call, or automatically on close when
  turned on. It only seals after a clean shutdown, holding redb's lock.
- **Verifying on open:** optional, because it reads the whole file. You can
  skip it, check the seal if there is one, or require a valid seal.

```rust
// Write, then seal explicitly.
let backend = Backend::writable(file, Options::default());
let db = redb::Builder::new().create_with_backend(backend)?;
// ... write transactions ...
drop(db);
seal("data.redb")?;

// Or seal automatically on every clean close.
let opts = Options { seal_on_close: true, ..Options::default() };

// Read an archive, requiring a valid seal.
let backend = Backend::read_only(file, Verify::RequireSeal)?;
let db = redb::Builder::new().open_read_only_with_backend(backend)?;
```

Plain redb can't open a sealed file, because the extra bytes don't match
the length recorded in its header. Open it through the backend, or unseal
it first:

```rust
redblue::unseal("data.redb")?;                 // returns the exact file redb wrote
let db = redb::Database::open("data.redb")?;
```

## Not in scope

- Security or tamper resistance.
- Forking or changing the formats of the storage systems we integrate with.
- Mandatory verification on open.

## Author

Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))

## License

[MIT](LICENSE)
