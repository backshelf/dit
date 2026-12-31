// The typed host for dit.wasm, server-only: it reads the module from disk and
// instantiates it synchronously. The export surface is
// crates/dit-wasm/src/lib.rs; the ABI version below must match its
// `ABI_VERSION` (a test compares them).

import { readFileSync } from "node:fs";

/** Changes with any export's name, signature or meaning. */
export const ABI_VERSION = 5;

/** Byte length of one pack record header: `[id 32][kind u8][payload len u32 LE]`. */
export const PACK_HEADER_BYTES = 37;

/** Object kind bytes, matching `dit_core::ObjectKind`. */
export const ObjectKind = {
  Blob: 1,
  Chunked: 2,
  Tree: 3,
  Save: 4,
  Commit: 5,
} as const;

export type ObjectKindValue = (typeof ObjectKind)[keyof typeof ObjectKind];

/** The DAW registry in registration order; a DAW's index is its position. */
export const DAWS = ["ableton"] as const;
export type Daw = (typeof DAWS)[number];

/** Codes `dit_last_error` reports. */
export const DitErrorCode = {
  None: 0,
  Malformed: 1,
  Corrupt: 2,
  Unsupported: 3,
  BadArgument: 4,
} as const;

/** What a set's parse yields: the JSON of the crate's `SetMeta`. */
export interface SetMeta {
  tempo: string | null;
  timeSignature: string | null;
  rootNote: string | null;
  scale: string | null;
  tracksCount: number | null;
  scenesCount: number | null;
  dawVersion: string | null;
  samplePaths: string[] | null;
  structure: SetStructure | null;
  blobDigests?: Record<string, string>;
}

export interface SetStructure {
  tracks: StructureTrack[];
  clips?: { audio: number; midi: number };
  scenes?: number;
  plugins?: Record<string, { host: string; manufacturer?: string }>;
  truncated?: boolean;
}

export interface StructureTrack {
  kind: "audio" | "midi" | "return" | "group" | "master" | "other";
  name: string;
  devices: string[];
  id?: number;
  groupId?: number;
  color?: string;
}

export type DeepChangeStatus = "added" | "removed" | "changed";

export interface DeepDiff {
  tracks: DeepTrackDiff[];
  sections: DeepSectionDiff[];
  samplesReplaced: string[];
  truncated: boolean;
}

export interface DeepTrackDiff {
  id: number | null;
  name: string;
  previousName?: string | null;
  kind: "audio" | "midi" | "return" | "group" | "master" | "other";
  status: DeepChangeStatus;
  groupPath?: string[];
  mixer?: DeepMixerDiff | null;
  routing?: DeepRoutingDiff | null;
  frozen?: { from: boolean | null; to: boolean | null } | null;
  devices: DeepDeviceDiff[];
  clips: DeepClipDiff[];
  automation: DeepAutomationDiff[];
}

export interface DeepMixerDiff {
  volumeDb?: { from: number | null; to: number | null } | null;
  pan?: { from: number | null; to: number | null } | null;
  panDisplay?: { from: string | null; to: string | null } | null;
  muted?: { from: boolean | null; to: boolean | null } | null;
  sends: DeepSendDiff[];
}

export interface DeepSendDiff {
  target: string;
  fromDb: number | null;
  toDb: number | null;
}

export interface DeepRoutingDiff {
  input?: { from: string | null; to: string | null } | null;
  output?: { from: string | null; to: string | null } | null;
}

export interface DeepDeviceParamDiff {
  name: string;
  from: string | null;
  to: string | null;
}

export interface DeepDeviceDiff {
  name: string;
  tag: string;
  status: DeepChangeStatus;
  isPlugin: boolean;
  bypassed?: { from: boolean | null; to: boolean | null } | null;
  params: DeepDeviceParamDiff[];
  moreParamsCount?: number;
  blobChanged: boolean;
  rackChanged: boolean;
}

export interface DeepMidiSummary {
  noteCountBefore: number;
  noteCountAfter: number;
  minKey: number | null;
  maxKey: number | null;
  minKeyName?: string | null;
  maxKeyName?: string | null;
  maxPolyphony: number;
}

export interface DeepClipDiff {
  kind: "audio" | "midi";
  name: string;
  status: DeepChangeStatus;
  sampleName?: string | null;
  barRange?: [number, number] | null;
  locator?: string | null;
  disabled?: { from: boolean | null; to: boolean | null } | null;
  contentChanged: boolean;
  midiSummary?: DeepMidiSummary | null;
}

export interface DeepAutomationDiff {
  target: string;
  status: DeepChangeStatus;
}

export interface DeepSectionDiff {
  tag: string;
  displayName?: string | null;
  status: DeepChangeStatus;
  mixer?: DeepMixerDiff | null;
  devices: DeepDeviceDiff[];
  automation: DeepAutomationDiff[];
  details: string[];
}

export interface DeepDiffOptions {
  fromMeta?: SetMeta | null;
  toMeta?: SetMeta | null;
  samplesReplaced?: string[];
}

/** One save's arrangement, matching `dit_core::Arrangement`. Times are absolute beats. */
export interface Arrangement {
  /** The end of the last arrangement clip; 0 with none. */
  lengthBeats: number;
  beatsPerBar: number;
  timeSignature?: string;
  /** As `SetMeta.tempo` writes it. */
  tempo?: string;
  /** The tempo is automated, so no exact duration follows from `tempo`. */
  tempoChanges: boolean;
  locators: ArrangementLocator[];
  tracks: ArrangementTrack[];
  /** Something was cut to fit the caps. `lengthBeats` still covers it. */
  truncated: boolean;
}

export interface ArrangementLocator {
  beat: number;
  name: string;
}

export interface ArrangementTrack {
  id?: number;
  name: string;
  kind: StructureTrack["kind"];
  color?: string;
  groupId?: number;
  clips: ArrangementClip[];
}

export interface ArrangementClip {
  start: number;
  end: number;
  name?: string;
  color?: string;
  muted?: boolean;
}

export interface ArrangementOptions {
  /** The save's own meta: supplies the track names its stored leaves mask. */
  meta?: SetMeta | null;
}

export type SampleKind = "project" | "outside" | "library";

/** One sample a save references, matching `dit_core::SampleRef`. */
export interface SampleRef {
  path: string;
  kind: SampleKind;
  relative?: string | null;
  object?: string | null;
  size?: number | null;
}

export interface TreeLeafInput {
  kind: "text" | "blob";
  tag?: string | null;
  object: string;
}

export interface TreePartInput {
  kind: "gap" | "track" | "section";
  tag?: string | null;
  id?: string | null;
  leaves: TreeLeafInput[];
}

export interface TreeInput {
  parts: TreePartInput[];
}

export interface PackRecordInput {
  /** Optional 32-byte object id or 64-char hex hash; computed from `(kind, body)` when omitted. */
  id?: Uint8Array | string;
  kind: ObjectKindValue;
  /** Object body (in-memory pack) or zstd frame (wire pack). */
  body: Uint8Array;
}

export interface DecodedPackHeader {
  hash: string;
  kind: number;
  validKind: boolean;
  length: number;
}

interface DitExports {
  memory: WebAssembly.Memory;
  dit_abi_version(): number;
  dit_daw_index(name: number, len: number): number;
  dit_last_error(): number;
  dit_alloc(bytes: number): number;
  dit_free(ptr: number, bytes: number): void;
  dit_parse(daw: number, xml: number, len: number): number;
  dit_materialise(
    daw: number,
    pack: number,
    len: number,
    tree: number,
    side: number,
  ): number;
  dit_deep_diff(
    daw: number,
    pack: number,
    packLen: number,
    fromTree: number,
    toTree: number,
    fromMeta: number,
    fromMetaLen: number,
    toMeta: number,
    toMetaLen: number,
    samplesReplaced: number,
    samplesReplacedLen: number,
  ): number;
  dit_arrangement(
    daw: number,
    pack: number,
    packLen: number,
    tree: number,
    meta: number,
    metaLen: number,
  ): number;
  dit_object_id(kind: number, body: number, len: number): number;
  dit_pack_new(): number;
  dit_pack_push(
    builder: number,
    id: number,
    kind: number,
    payload: number,
    payloadLen: number,
  ): number;
  dit_pack_finish(builder: number): number;
  dit_pack_free(builder: number): number;
  dit_pack_record_header(id: number, kind: number, payloadLen: number): number;
  dit_decode_pack_header(header: number, len: number): number;
  dit_encode_tree(spec: number, len: number): number;
  dit_decode_tree_text_leaves(tree: number, len: number): number;
  dit_encode_chunked(ids: number, len: number): number;
  dit_decode_chunked(body: number, len: number): number;
  dit_replaced_samples(
    earlier: number,
    earlierLen: number,
    later: number,
    laterLen: number,
  ): number;
  dit_result_ptr(handle: number): number;
  dit_result_len(handle: number): number;
  dit_result_free(handle: number): number;
}

const ID_LEN = 32;
const HEX_ID_RE = /^[0-9a-f]{64}$/i;
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();
const EMPTY_BYTES = new Uint8Array(0);

function toObjectIdBytes(id: Uint8Array | string): Uint8Array {
  if (typeof id === "string") {
    if (!HEX_ID_RE.test(id)) {
      throw new RangeError(
        `object id hex must be 64 hex chars, got ${id.length}`,
      );
    }
    return new Uint8Array(Buffer.from(id, "hex"));
  }
  if (id.byteLength !== ID_LEN) {
    throw new RangeError(`object ids are ${ID_LEN} bytes`);
  }
  return id;
}

export class DitError extends Error {
  readonly code: number;

  constructor(code: number, what: string) {
    const name = Object.entries(DitErrorCode).find(([, c]) => c === code)?.[0];
    super(`${what} failed: ${name ?? "unknown error"} (${code})`);
    this.name = "DitError";
    this.code = code;
  }
}

/** A typed handle on one instantiated module. */
export class Dit {
  readonly exports: DitExports;
  private readonly dawIndices = new Map<string, number>();

  constructor(exports: DitExports) {
    const version = exports.dit_abi_version() >>> 0;
    if (version !== ABI_VERSION) {
      throw new Error(
        `dit.wasm speaks ABI ${version}, this loader speaks ${ABI_VERSION}`,
      );
    }
    this.exports = exports;
  }

  /** Resolves a DAW id to its module registry index via `dit_daw_index`, cached per instance. */
  dawIndex(daw: Daw): number {
    const cached = this.dawIndices.get(daw);
    if (cached !== undefined) return cached;
    const encoded = textEncoder.encode(daw);
    const index = this.withBytes(encoded, (ptr) =>
      this.exports.dit_daw_index(ptr, encoded.byteLength),
    );
    if (index < 0) {
      throw new DitError(this.exports.dit_last_error(), `dawIndex(${daw})`);
    }
    this.dawIndices.set(daw, index);
    return index;
  }

  /** Parses the gunzipped XML of a set into its `SetMeta`. */
  parse(daw: Daw, xml: Uint8Array): SetMeta {
    const index = this.dawIndex(daw);
    const bytes = this.withBytes(xml, (ptr) =>
      this.result(this.exports.dit_parse(index, ptr, xml.byteLength), "parse"),
    );
    return JSON.parse(textDecoder.decode(bytes)) as SetMeta;
  }

  /**
   * Rebuilds the XML document of a save from a pack of its objects (records of
   * `[id 32][kind u8][body length u32 LE][body]`), the tree at `treeId` and the
   * side list Blob at `sideId`. The caller gzips the result.
   */
  materialise(
    daw: Daw,
    pack: Uint8Array,
    treeId: Uint8Array,
    sideId: Uint8Array,
  ): Uint8Array {
    const index = this.dawIndex(daw);
    if (treeId.byteLength !== ID_LEN || sideId.byteLength !== ID_LEN) {
      throw new RangeError(`object ids are ${ID_LEN} bytes`);
    }
    return this.withBytes(pack, (packPtr) =>
      this.withBytes(treeId, (treePtr) =>
        this.withBytes(sideId, (sidePtr) =>
          this.result(
            this.exports.dit_materialise(
              index,
              packPtr,
              pack.byteLength,
              treePtr,
              sidePtr,
            ),
            "materialise",
          ),
        ),
      ),
    );
  }

  /**
   * Computes a structured deep diff between two saves from a Text-leaf-only
   * pack of their objects (Tree objects and Text leaves only; Blob leaves are
   * never read and need not be present in the pack), `fromTreeId` and
   * `toTreeId`, plus optional metadata and replaced sample names.
   */
  deepDiff(
    daw: Daw,
    pack: Uint8Array,
    fromTreeId: Uint8Array,
    toTreeId: Uint8Array,
    options?: DeepDiffOptions,
  ): DeepDiff {
    const index = this.dawIndex(daw);
    if (fromTreeId.byteLength !== ID_LEN || toTreeId.byteLength !== ID_LEN) {
      throw new RangeError(`object ids are ${ID_LEN} bytes`);
    }
    const fromMetaBytes = options?.fromMeta
      ? textEncoder.encode(JSON.stringify(options.fromMeta))
      : EMPTY_BYTES;
    const toMetaBytes = options?.toMeta
      ? textEncoder.encode(JSON.stringify(options.toMeta))
      : EMPTY_BYTES;
    const samplesBytes =
      options?.samplesReplaced && options.samplesReplaced.length > 0
        ? textEncoder.encode(JSON.stringify(options.samplesReplaced))
        : EMPTY_BYTES;

    const bytes = this.withBytes(pack, (packPtr) =>
      this.withBytes(fromTreeId, (fromTreePtr) =>
        this.withBytes(toTreeId, (toTreePtr) =>
          this.withBytes(fromMetaBytes, (fromMetaPtr) =>
            this.withBytes(toMetaBytes, (toMetaPtr) =>
              this.withBytes(samplesBytes, (samplesPtr) =>
                this.result(
                  this.exports.dit_deep_diff(
                    index,
                    packPtr,
                    pack.byteLength,
                    fromTreePtr,
                    toTreePtr,
                    fromMetaPtr,
                    fromMetaBytes.byteLength,
                    toMetaPtr,
                    toMetaBytes.byteLength,
                    samplesPtr,
                    samplesBytes.byteLength,
                  ),
                  "deepDiff",
                ),
              ),
            ),
          ),
        ),
      ),
    );
    return JSON.parse(textDecoder.decode(bytes)) as DeepDiff;
  }

  /**
   * Reads where one save's clips and locators sit on the timeline, from the
   * same Text-leaf-only pack `deepDiff` takes. Without `options.meta`, masked
   * track names come back empty.
   */
  arrangement(
    daw: Daw,
    pack: Uint8Array,
    treeId: Uint8Array,
    options?: ArrangementOptions,
  ): Arrangement {
    const index = this.dawIndex(daw);
    if (treeId.byteLength !== ID_LEN) {
      throw new RangeError(`object ids are ${ID_LEN} bytes`);
    }
    const metaBytes = options?.meta
      ? textEncoder.encode(JSON.stringify(options.meta))
      : EMPTY_BYTES;

    const bytes = this.withBytes(pack, (packPtr) =>
      this.withBytes(treeId, (treePtr) =>
        this.withBytes(metaBytes, (metaPtr) =>
          this.result(
            this.exports.dit_arrangement(
              index,
              packPtr,
              pack.byteLength,
              treePtr,
              metaPtr,
              metaBytes.byteLength,
            ),
            "arrangement",
          ),
        ),
      ),
    );
    return JSON.parse(textDecoder.decode(bytes)) as Arrangement;
  }

  /** Computes the 32-byte content-addressed object id (`SHA-256(kind ‖ body)`). */
  objectId(kind: ObjectKindValue, body: Uint8Array): Uint8Array<ArrayBuffer> {
    return this.withBytes(body, (ptr) =>
      this.result(
        this.exports.dit_object_id(kind, ptr, body.byteLength),
        "objectId",
      ),
    );
  }

  /** Computes the 64-character lowercase hex object hash (`SHA-256(kind ‖ body)`). */
  objectHash(kind: ObjectKindValue, body: Uint8Array): string {
    return Buffer.from(this.objectId(kind, body)).toString("hex");
  }

  /**
   * Builds a binary pack (`[id 32][kind u8][payload len u32 LE][payload]*`).
   * Records without an explicit `id` have their id computed from `(kind, body)`.
   */
  buildPack(records: readonly PackRecordInput[]): Uint8Array<ArrayBuffer> {
    let builder = this.exports.dit_pack_new() >>> 0;
    if (builder === 0) {
      throw new DitError(this.exports.dit_last_error(), "buildPack");
    }
    try {
      for (const record of records) {
        const idBytes =
          record.id !== undefined ? toObjectIdBytes(record.id) : EMPTY_BYTES;
        const ok = this.withBytes(idBytes, (idPtr) =>
          this.withBytes(record.body, (bodyPtr) =>
            this.exports.dit_pack_push(
              builder,
              idPtr,
              record.kind,
              bodyPtr,
              record.body.byteLength,
            ),
          ),
        );
        if (ok === 0) {
          throw new DitError(this.exports.dit_last_error(), "buildPack");
        }
      }
      const handle = this.exports.dit_pack_finish(builder) >>> 0;
      builder = 0;
      return this.result(handle, "buildPack");
    } finally {
      if (builder !== 0) {
        this.exports.dit_pack_free(builder);
      }
    }
  }

  /**
   * Encodes one 37-byte pack record header (`[id 32][kind u8][payload len u32 LE]`).
   */
  packRecordHeader(
    id: Uint8Array | string,
    kind: ObjectKindValue,
    payloadLength: number,
  ): Uint8Array<ArrayBuffer> {
    if (
      !Number.isInteger(payloadLength) ||
      payloadLength < 0 ||
      payloadLength > 0xffff_ffff
    ) {
      throw new RangeError(
        `pack record payload length must be a u32, got ${payloadLength}`,
      );
    }
    const idBytes = toObjectIdBytes(id);
    return this.withBytes(idBytes, (idPtr) =>
      this.result(
        this.exports.dit_pack_record_header(idPtr, kind, payloadLength),
        "packRecordHeader",
      ),
    );
  }

  /** Decodes a 37-byte pack record header into `{ hash, kind, validKind, length }`. */
  decodePackHeader(header: Uint8Array): DecodedPackHeader {
    const bytes = this.withBytes(header, (ptr) =>
      this.result(
        this.exports.dit_decode_pack_header(ptr, header.byteLength),
        "decodePackHeader",
      ),
    );
    return JSON.parse(textDecoder.decode(bytes)) as DecodedPackHeader;
  }

  /** Encodes a `Tree` object body in dit's canonical binary format. */
  encodeTree(tree: TreeInput): Uint8Array<ArrayBuffer> {
    const specBytes = textEncoder.encode(JSON.stringify(tree));
    return this.withBytes(specBytes, (ptr) =>
      this.result(
        this.exports.dit_encode_tree(ptr, specBytes.byteLength),
        "encodeTree",
      ),
    );
  }

  /**
   * Decodes a stored `Tree` object body and returns the hex object ids of its
   * `LeafKind::Text` leaves in tree order, skipping every `LeafKind::Blob` leaf.
   */
  decodeTreeTextLeaves(body: Uint8Array): string[] {
    const bytes = this.withBytes(body, (ptr) =>
      this.result(
        this.exports.dit_decode_tree_text_leaves(ptr, body.byteLength),
        "decodeTreeTextLeaves",
      ),
    );
    return JSON.parse(textDecoder.decode(bytes)) as string[];
  }

  /** Encodes a list of hex chunk ids into a `Chunked` object body. */
  encodeChunked(chunkHashes: readonly string[]): Uint8Array<ArrayBuffer> {
    const idsBytes = textEncoder.encode(JSON.stringify(chunkHashes));
    return this.withBytes(idsBytes, (ptr) =>
      this.result(
        this.exports.dit_encode_chunked(ptr, idsBytes.byteLength),
        "encodeChunked",
      ),
    );
  }

  /** Decodes a `Chunked` object body into its ordered list of hex chunk ids. */
  decodeChunked(body: Uint8Array): string[] {
    const bytes = this.withBytes(body, (ptr) =>
      this.result(
        this.exports.dit_decode_chunked(ptr, body.byteLength),
        "decodeChunked",
      ),
    );
    return JSON.parse(textDecoder.decode(bytes)) as string[];
  }

  /**
   * Returns the deduplicated file names of tracked project samples whose object
   * hash changed between `earlier` and `later`, in `later`'s order.
   */
  replacedSamples(
    earlier?: readonly SampleRef[] | null,
    later?: readonly SampleRef[] | null,
  ): string[] {
    const earlierBytes =
      earlier && earlier.length > 0
        ? textEncoder.encode(JSON.stringify(earlier))
        : EMPTY_BYTES;
    const laterBytes =
      later && later.length > 0
        ? textEncoder.encode(JSON.stringify(later))
        : EMPTY_BYTES;
    const bytes = this.withBytes(earlierBytes, (earlierPtr) =>
      this.withBytes(laterBytes, (laterPtr) =>
        this.result(
          this.exports.dit_replaced_samples(
            earlierPtr,
            earlierBytes.byteLength,
            laterPtr,
            laterBytes.byteLength,
          ),
          "replacedSamples",
        ),
      ),
    );
    return JSON.parse(textDecoder.decode(bytes)) as string[];
  }

  /** Copies `data` into freshly allocated module memory for the length of `fn`. */
  private withBytes<T>(data: Uint8Array, fn: (ptr: number) => T): T {
    if (data.byteLength === 0) return fn(0);
    const ptr = this.exports.dit_alloc(data.byteLength) >>> 0;
    if (ptr === 0) {
      throw new DitError(this.exports.dit_last_error(), "dit_alloc");
    }
    try {
      new Uint8Array(this.exports.memory.buffer, ptr, data.byteLength).set(
        data,
      );
      return fn(ptr);
    } finally {
      this.exports.dit_free(ptr, data.byteLength);
    }
  }

  /** Copies a result out of module memory and frees it; 0 is a failure. */
  private result(handle: number, what: string): Uint8Array<ArrayBuffer> {
    if (handle === 0) throw new DitError(this.exports.dit_last_error(), what);
    try {
      const ptr = this.exports.dit_result_ptr(handle) >>> 0;
      const len = this.exports.dit_result_len(handle) >>> 0;
      return new Uint8Array(this.exports.memory.buffer, ptr, len).slice();
    } finally {
      this.exports.dit_result_free(handle);
    }
  }
}

/**
 * The built module, found relative to this file: `pkg/dit.wasm` sits beside
 * the package's source.
 */
export const ditWasmUrl = new URL("../pkg/dit.wasm", import.meta.url);

let compiled: WebAssembly.Module | undefined;

/**
 * The compiled module, read and compiled once per process. A module holds no
 * memory of its own, so sharing it is cheap; instances are made from it.
 */
export function compileDit(): WebAssembly.Module {
  if (compiled) return compiled;
  let bytes: Uint8Array<ArrayBuffer>;
  try {
    bytes = readFileSync(ditWasmUrl);
  } catch {
    throw new Error(
      `dit.wasm not found at ${ditWasmUrl.pathname}: run \`bun run build\` in @backshelf/dit-wasm`,
    );
  }
  compiled = new WebAssembly.Module(bytes);
  return compiled;
}

/**
 * A fresh instance of the compiled module, with memory of its own that is
 * reclaimed once the `Dit` is unreachable. Each call is a separate instance.
 */
export function loadDit(): Dit {
  const instance = new WebAssembly.Instance(compileDit(), {});
  return new Dit(instance.exports as unknown as DitExports);
}
