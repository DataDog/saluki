/**
 * Shared vocabulary for Saluki performance queries: first-party scope, test code,
 * the library primitives that do expensive work, and the data each one consumes.
 *
 * Primitives are keyed by the canonical path CodeQL resolves for the call
 * target, so a call whose target is unresolved is never classified.
 */

import rust
import codeql.rust.dataflow.DataFlow
import codeql.rust.dataflow.Ssa
import codeql.rust.controlflow.ControlFlowGraph
import codeql.rust.controlflow.BasicBlocks
import codeql.rust.internal.typeinference.TypeInference as TI
import codeql.rust.internal.typeinference.Type

/** Holds if `n` lies in the checkout rather than in a dependency skeleton. */
predicate inRepo(Locatable n) { exists(n.getFile().getRelativePath()) }

/** Holds if `n` is hand-written first-party code, not a macro expansion. */
predicate handWritten(AstNode n) { inRepo(n) and not n.isInMacroExpansion() }

/**
 * Test directories, `*_tests.rs`/`tests.rs` files, `test_*.rs` helpers such as
 * fixtures, examples, and correctness tools.
 */
private predicate testPath(File f) {
  f.getRelativePath().matches("bin/correctness/%")
  or
  f.getRelativePath()
      .regexpMatch("(.*/)?(tests?|test-support|benches|fuzz|fixtures|examples)/.*|(.*/)?(tests?|\\w+_tests?|test_\\w+)\\.rs|(.*/)?bin/[\\w-]*-test(-[\\w-]+)?\\.rs")
}

/** A `#[test]`-style function (including `tokio::test`), or a module named like a test module. */
private predicate testAttr(AstNode i) {
  i.(Function).getAnAttr().(Attr).getMeta().(PathMeta).getPath().getText() = "test"
  or
  i.(Module).getName().getText().regexpMatch("tests?|.*_tests?")
}

/** Holds if `n` is in a test file, a test function, or a module named like a test module. */
bindingset[n]
pragma[inline_late]
predicate inTestCode(AstNode n) {
  testPath(n.getFile())
  or
  exists(AstNode i | i = n.getParentNode+() and testAttr(i))
}

/** A short human label for where `n` lives: production or test. */
bindingset[n]
string scope(AstNode n) { if inTestCode(n) then result = "test" else result = "production" }

/**
 * Holds if `f` is a library primitive of `kind` (what it does) and `family`
 * (which codec, hash, or facility) whose consumed data is at argument `pos`.
 * Position `-1` is the receiver.
 */
predicate primitive(Function f, string kind, string family, int pos) {
  exists(string p | p = f.getCanonicalPath() |
    // Encoding to bytes or text.
    p.regexpMatch("serde_json::ser::to_(vec|string|vec_pretty|string_pretty)") and
    kind = "encode" and family = "json" and pos = 0
    or
    p.regexpMatch("serde_json::ser::to_writer(_pretty)?") and
    kind = "encode" and family = "json" and pos = 1
    or
    p.regexpMatch("serde_norway::ser::to_(string|vec)") and
    kind = "encode" and family = "yaml" and pos = 0
    or
    p = "ciborium::ser::into_writer" and kind = "encode" and family = "cbor" and pos = 0
    or
    p = ["<prost::message::Message>::encode_to_vec", "<prost::message::Message>::encode"] and
    kind = "encode" and family = "protobuf" and pos = -1
    or
    p = "hex::encode" and kind = "encode" and family = "hex" and pos = 0
    or
    // Decoding from bytes or text.
    p.regexpMatch("serde_json::de::from_(slice|str|reader)") and
    kind = "decode" and family = "json" and pos = 0
    or
    p.regexpMatch("serde_norway::de::from_(slice|str)") and
    kind = "decode" and family = "yaml" and pos = 0
    or
    p = "ciborium::de::from_reader" and kind = "decode" and family = "cbor" and pos = 0
    or
    p = "<prost::message::Message>::decode" and kind = "decode" and family = "protobuf" and pos = 0
    or
    p = ["hex::decode", "hex::decode_to_slice"] and kind = "decode" and family = "hex" and pos = 0
    or
    // A `serde_json::Value` tree is an intermediate representation, not an encoding.
    p = "serde_json::value::to_value" and kind = "to-value" and family = "json" and pos = 0
    or
    p = "serde_json::value::from_value" and kind = "from-value" and family = "json" and pos = 0
    or
    // Digests.
    p = "blake3::hash" and kind = "digest" and family = "blake3" and pos = 0
    or
    p = "blake3::keyed_hash" and kind = "digest" and family = "blake3" and pos = 1
    or
    p = "<blake3::Hasher>::update" and kind = "digest" and family = "blake3" and pos = 0
    or
    p = ["<_ as digest::digest::Digest>::digest", "<_ as digest::digest::Digest>::update"] and
    kind = "digest" and family = "rustcrypto" and pos = 0
    or
    p = "crc64::crc64" and kind = "digest" and family = "crc64" and pos = 1
    or
    p = "<crc32fast::Hasher>::update" and kind = "digest" and family = "crc32" and pos = 0
    or
    // Compression.
    p = ["zstd::stream::functions::encode_all", "zstd::bulk::compress"] and
    kind = "compress" and family = "zstd" and pos = 0
    or
    p = "<zstd::bulk::compressor::Compressor>::compress_to_buffer" and
    kind = "compress" and family = "zstd" and pos = 0
    or
    p = ["zstd::stream::functions::decode_all", "zstd::bulk::decompress"] and
    kind = "decompress" and family = "zstd" and pos = 0
    or
    // Filesystem reads and path resolution.
    p =
      [
        "std::fs::read", "std::fs::read_to_string", "tokio::fs::read::read",
        "tokio::fs::read_to_string::read_to_string"
      ] and
    kind = "fs-read" and family = "fs" and pos = 0
    or
    p = ["std::fs::canonicalize", "tokio::fs::canonicalize::canonicalize"] and
    kind = "canonicalize" and family = "fs" and pos = 0
    or
    p = "<std::path::Path>::canonicalize" and kind = "canonicalize" and family = "fs" and pos = -1
  )
}

/** Gets the argument of `c` at `pos`, where `-1` is the receiver. */
Expr argAt(Call c, int pos) {
  pos = -1 and result = c.(MethodCall).getReceiver()
  or
  result = c.getPositionalArgument(pos)
}

/** Holds if `c` calls a primitive of `kind` and `family` that consumes `data`. */
predicate primitiveCall(Call c, string kind, string family, Expr data) {
  exists(int pos | primitive(c.getStaticTarget(), kind, family, pos) and data = argAt(c, pos))
}

/** The slice sorts. Position `-1` (the receiver) is the sorted data. */
predicate sortTarget(Function f, string ord) {
  exists(string m |
    f.getCanonicalPath() = "<[]>::" + m and
    m.regexpMatch("sort(_unstable)?(_by(_cached)?_key|_by)?")
  |
    if m.regexpMatch("sort(_unstable)?") then ord = "natural" else ord = "custom"
  )
}

/**
 * Holds if `e` reads the value of SSA definition `def`, optionally through a
 * field path `path`, borrows, parentheses, and view methods that return the
 * same data (`as_slice`, `as_bytes`, ...). Two expressions with the same
 * `def` and `path` denote the same data unless a field was mutated in place.
 */
predicate sameDataAccess(Expr e, Ssa::Definition def, string path) {
  e = def.getARead() and path = ""
  or
  exists(FieldExpr fe, string p |
    fe = e and sameDataAccess(fe.getContainer(), def, p) and path = p + "." + fe.getIdentifier().getText()
  )
  or
  sameDataAccess(e.(RefExpr).getExpr(), def, path)
  or
  sameDataAccess(e.(ParenExpr).getExpr(), def, path)
  or
  exists(MethodCallExpr m |
    m = e and
    m.getIdentifier().getText() =
      ["as_slice", "as_bytes", "as_ref", "as_str", "as_path", "as_os_str", "deref", "borrow"] and
    not exists(m.getArgList().getAnArg()) and
    sameDataAccess(m.getReceiver(), def, path)
  )
}

/** Holds if `n2` executes after `n1` on every path that reaches `n2`. */
predicate alwaysAfter(AstNode n1, AstNode n2) {
  exists(CfgNode c1, CfgNode c2, BasicBlock b1, BasicBlock b2, int i1, int i2 |
    c1.getAstNode() = n1 and
    c2.getAstNode() = n2 and
    b1.getNode(i1) = c1 and
    b2.getNode(i2) = c2
  |
    b1 = b2 and i1 < i2
    or
    b1.strictlyDominates(b2)
  )
}

/**
 * Holds if `n` is the read of `e` or the value after the call that consumes
 * `e`. Both must be cut: later reads see the value through use-use flow from
 * the read as well as through the post-update node.
 */
predicate readOrUpdate(DataFlow::Node n, Expr e) {
  n.asExpr() = e or n.(DataFlow::PostUpdateNode).getPreUpdateNode().asExpr() = e
}

/** Resolved blocking operations, not cheap builders or in-memory metadata access. */
predicate blocking(Call c) {
  exists(string p | p = c.getStaticTarget().getCanonicalPath() |
    p.regexpMatch("std::fs::(read|read_to_string|write|metadata|symlink_metadata|read_dir|read_link|canonicalize|remove_file|remove_dir|remove_dir_all|rename|copy|hard_link|create_dir|create_dir_all|set_permissions)")
    or
    p.regexpMatch("<std::fs::(File|OpenOptions|DirBuilder|DirEntry)>::(open|create|create_new|metadata|file_type|sync_all|sync_data|set_len|set_permissions)")
    or
    p.regexpMatch("<std::fs::File as .*::(Read|Write|Seek|FileExt)>::(read|read_exact|read_to_end|read_to_string|read_at|read_exact_at|write|write_all|write_fmt|write_at|write_all_at|flush|seek|rewind|stream_position)")
    or
    // Default trait methods resolve to Read/Write, not the concrete impl.
    p.regexpMatch("<(alloc|core|std)::io::.*(Read|Write|Seek)>::(read|read_exact|read_to_end|read_to_string|write|write_all|write_fmt|flush|seek|rewind|stream_position)") and
    TI::inferType(c.(MethodCall).getReceiver()).(StructType).getTypeItem().(Addressable)
        .getCanonicalPath().regexpMatch("std::(fs::File|net::.*::(TcpStream|UdpSocket))")
    or
    p.regexpMatch("std::thread::(functions::)?sleep")
    or
    p.regexpMatch("<std::process::(Command|Child)>::(output|status|wait|wait_with_output)")
    or
    p.regexpMatch("<std::net::.*( as .*::(Read|Write))?>::(connect|connect_timeout|accept|read|read_exact|read_to_end|read_to_string|write|write_all|write_fmt|flush|recv|recv_from|peek|peek_from|send|send_to)")
    or
    p.regexpMatch("<.* as std::net::.*::ToSocketAddrs>::to_socket_addrs")
    or
    p.regexpMatch("<(std::sync::mpsc::Receiver|crossbeam_channel::channel::Receiver|flume::Receiver)>::recv(_timeout|_deadline)?")
    or
    p.regexpMatch("<tokio::sync::.*::(Receiver|UnboundedReceiver)>::blocking_recv")
    or
    p.regexpMatch("(<reqwest::blocking::.*>::(send|execute|build|new|text|bytes|json|copy_to|read)|reqwest::blocking::get)")
  )
}

/** A location string `path:line` for report text. */
string loc(AstNode n) { result = n.getFile().getRelativePath() + ":" + n.getLocation().getStartLine() }
