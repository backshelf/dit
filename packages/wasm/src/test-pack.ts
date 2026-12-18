// Builds dit objects and packs through `dit.wasm` for tests of the wasm host,
// server tests, and the demo seed: both uncompressed in-memory packs and
// zstd-framed wire packs for `POST /repos/:id/objects`.

import { constants, zstdCompressSync } from "node:zlib";
import {
  type Dit,
  ObjectKind,
  type ObjectKindValue,
  type TreeInput,
  loadDit,
} from "./wasm.js";

export const BLOB = ObjectKind.Blob;
export const CHUNKED = ObjectKind.Chunked;
export const TREE = ObjectKind.Tree;

const enc = new TextEncoder();

let cachedDit: Dit | undefined;
function dit(): Dit {
  cachedDit ??= loadDit();
  return cachedDit;
}

const hex = (bytes: Uint8Array): string => Buffer.from(bytes).toString("hex");

/** One object as dit stores it: its id, kind and uncompressed body. */
export interface PackObject {
  id: Uint8Array;
  kind: ObjectKindValue;
  body: Uint8Array;
}

/** One object as a wire pack carries it: its id as hex, its kind and its zstd frame. */
export interface PackRecord {
  hash: string;
  kind: ObjectKindValue;
  frame: Uint8Array;
}

/** `parts` end to end, as one buffer. */
export function concat(parts: readonly Uint8Array[]): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.byteLength, 0));
  let at = 0;
  for (const part of parts) {
    out.set(part, at);
    at += part.byteLength;
  }
  return out;
}

/** `parts` end to end, as one request body. */
export const concatBytes = (...parts: Uint8Array[]): Uint8Array<ArrayBuffer> =>
  concat(parts);

/** The 32-byte object id of `(kind, body)`, computed by `dit.wasm`. */
export function idOf(
  kind: ObjectKindValue,
  body: Uint8Array,
): Uint8Array<ArrayBuffer> {
  return dit().objectId(kind, body);
}

/** One uncompressed pack record: `[id 32][kind u8][body length u32 LE][body]`. */
export function packRecord(
  kind: ObjectKindValue,
  body: Uint8Array,
): Uint8Array<ArrayBuffer> {
  return dit().buildPack([{ kind, body }]);
}

/** Encodes a `Tree` object body via `dit.wasm`. */
export function encodeTree(tree: TreeInput): Uint8Array<ArrayBuffer> {
  return dit().encodeTree(tree);
}

/** Encodes a `Chunked` object body via `dit.wasm`. */
export function encodeChunked(
  chunkHashes: readonly string[],
): Uint8Array<ArrayBuffer> {
  return dit().encodeChunked(chunkHashes);
}

/** A tree body of one Gap part holding a Text leaf per id (no tags, no part id). */
export function treeBody(
  leafIds: readonly Uint8Array[],
): Uint8Array<ArrayBuffer> {
  return dit().encodeTree({
    parts: [
      {
        kind: "gap",
        leaves: leafIds.map((id) => ({ kind: "text", object: hex(id) })),
      },
    ],
  });
}

/**
 * The objects of a save whose XML is `chunks` as Text leaves: one Blob per
 * leaf, the side list Blob and the tree, with the ids of the tree and side.
 */
export function buildObjects(
  chunks: readonly Uint8Array[] | readonly string[],
) {
  const instance = dit();
  const leaves = chunks.map((chunk) =>
    typeof chunk === "string" ? enc.encode(chunk) : chunk,
  );
  const side = enc.encode("[]");
  const leafIds = leaves.map((leaf) => instance.objectId(BLOB, leaf));
  const tree = instance.encodeTree({
    parts: [
      {
        kind: "gap",
        leaves: leafIds.map((id) => ({ kind: "text", object: hex(id) })),
      },
    ],
  });
  const sideId = instance.objectId(BLOB, side);
  const treeId = instance.objectId(TREE, tree);
  const objects: PackObject[] = [
    ...leaves.map((body, i) => ({ id: leafIds[i]!, kind: BLOB, body })),
    { id: sideId, kind: BLOB, body: side },
    { id: treeId, kind: TREE, body: tree },
  ];
  return { objects, treeId, sideId };
}

/** A pack whose save is `chunks` as Text leaves; returns the pack and both ids. */
export function buildPack(chunks: readonly string[]) {
  const { objects, treeId, sideId } = buildObjects(chunks);
  return {
    pack: dit().buildPack(objects),
    treeId,
    sideId,
  };
}

/**
 * An object as dit stores and packs it for `POST /repos/:id/objects`: its kind
 * byte and `content`, compressed at zstd level 3 and named by its `dit.wasm`
 * object hash. `frameKind` writes a different first byte into the frame than
 * the header carries, for a case that needs the two to disagree. `params` are
 * further zstd compression parameters, such as leaving the content size out of
 * the frame.
 */
export function objectRecord(
  content: string | Uint8Array,
  kind: ObjectKindValue = ObjectKind.Blob,
  frameKind: ObjectKindValue = kind,
  params: Record<number, number> = {},
): PackRecord {
  const body = typeof content === "string" ? enc.encode(content) : content;
  const hash = dit().objectHash(frameKind, body);
  const raw = concat([Uint8Array.of(frameKind), body]);
  return {
    hash,
    kind,
    frame: new Uint8Array(
      zstdCompressSync(raw, {
        params: { [constants.ZSTD_c_compressionLevel]: 3, ...params },
      }),
    ),
  };
}

/**
 * A wire pack record, `[id 32][kind u8][length u32 LE][frame]`, encoded by
 * `dit.wasm`. `length` overrides the header's declared frame length when a test
 * needs the header to disagree with `frame.length`.
 */
export function recordBytes(
  { hash, kind, frame }: PackRecord,
  length = frame.length,
): Uint8Array<ArrayBuffer> {
  if (length === frame.length) {
    return dit().buildPack([{ id: hash, kind, body: frame }]);
  }
  return concat([dit().packRecordHeader(hash, kind, length), frame]);
}

/** The wire pack of `records`, in order, encoded by `dit.wasm`. */
export function packOf(...records: PackRecord[]): Uint8Array<ArrayBuffer> {
  return dit().buildPack(
    records.map(({ hash, kind, frame }) => ({ id: hash, kind, body: frame })),
  );
}
