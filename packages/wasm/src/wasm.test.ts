import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";

import {
  BLOB,
  TREE,
  buildPack,
  encodeTree,
  idOf,
  objectRecord,
  packOf,
  recordBytes,
} from "./test-pack";
import {
  ABI_VERSION,
  DAWS,
  DitError,
  DitErrorCode,
  ObjectKind,
  PACK_HEADER_BYTES,
  type SetMeta,
  compileDit,
  loadDit,
} from "./wasm";

const enc = new TextEncoder();

const XML =
  '<?xml version="1.0" encoding="UTF-8"?><Ableton><LiveSet/></Ableton>';

describe("loadDit", () => {
  test("caches the compiled module while isolating each instance and its memory", () => {
    expect(compileDit()).toBe(compileDit());
    const a = loadDit();
    const b = loadDit();
    expect(a.exports).not.toBe(b.exports);
    expect(a.exports.memory).not.toBe(b.exports.memory);
  });

  test("matches the crate's ABI_VERSION constant", () => {
    const source = readFileSync(
      new URL("../../../crates/dit-wasm/src/lib.rs", import.meta.url),
      "utf8",
    );
    const match = /pub const ABI_VERSION: u32 = (\d+);/.exec(source);
    expect(Number(match?.[1])).toBe(ABI_VERSION);
    expect(loadDit().exports.dit_abi_version()).toBe(ABI_VERSION);
  });

  test("matches the Rust registry DAWS list and resolves indices dynamically via dit_daw_index", () => {
    const dit = loadDit();
    for (let i = 0; i < DAWS.length; i++) {
      expect(dit.dawIndex(DAWS[i]!)).toBe(i);
    }
    const dawsLib = readFileSync(
      new URL("../../../crates/dit-daws/src/lib.rs", import.meta.url),
      "utf8",
    );
    const vecMatch = /Registry::new\(vec!\[([^\]]*)\]\)/.exec(dawsLib);
    expect(vecMatch).not.toBeNull();
    const entries = (vecMatch?.[1] ?? "")
      .split(",")
      .map((item) => item.trim())
      .filter((item) => item.length > 0);
    expect(entries.length).toBe(DAWS.length);
  });
});

describe("Dit.parse", () => {
  test("reads metadata from a real Ableton fixture", () => {
    const als = readFileSync(
      new URL(
        "../../../crates/dit-daw-ableton/fixtures/Contract Fixtures Project/Arranged Set.als",
        import.meta.url,
      ),
    );
    const meta = loadDit().parse("ableton", Bun.gunzipSync(als));
    expect(meta.tempo).not.toBeNull();
    expect(meta.tracksCount).toBeGreaterThan(0);
    expect(meta.structure?.tracks.length).toBeGreaterThan(0);
  });

  test("throws Malformed DitError for invalid input", () => {
    const error = catchError(() =>
      loadDit().parse("ableton", enc.encode("not xml at all")),
    );
    expect(error).toBeInstanceOf(DitError);
    expect((error as DitError).code).toBe(DitErrorCode.Malformed);
  });
});

describe("Dit.materialise", () => {
  test("rebuilds a document from single and multiple leaves in order", () => {
    const single = buildPack([XML]);
    expect(
      new TextDecoder().decode(
        loadDit().materialise(
          "ableton",
          single.pack,
          single.treeId,
          single.sideId,
        ),
      ),
    ).toBe(XML);

    const multi = buildPack([XML.slice(0, 40), XML.slice(40)]);
    expect(
      new TextDecoder().decode(
        loadDit().materialise(
          "ableton",
          multi.pack,
          multi.treeId,
          multi.sideId,
        ),
      ),
    ).toBe(XML);
  });

  test("throws Corrupt DitError when a body byte is flipped", () => {
    const { pack, treeId, sideId } = buildPack([XML]);
    pack.set([(pack[40] ?? 0) ^ 0xff], 40);
    const error = catchError(() =>
      loadDit().materialise("ableton", pack, treeId, sideId),
    );
    expect(error).toBeInstanceOf(DitError);
    expect((error as DitError).code).toBe(DitErrorCode.Corrupt);
  });
});

describe("Dit.deepDiff", () => {
  test("diffs two trees from a pack containing ONLY Trees and Text leaves with ZERO Blob leaf objects", () => {
    const gapText = enc.encode(
      `<LiveSet><Locators><Locators><Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator><Locator Id="1"><Time Value="64" /><Name Value="Chorus" /></Locator></Locators></Locators></LiveSet>`,
    );
    const trackBeforeHead = enc.encode(
      `<MidiTrack Id="1"><DeviceChain><Mixer><Speaker><Manual Value="true" /></Speaker><Volume><Manual Value="1.0" /></Volume><Pan><Manual Value="0.0" /></Pan><Sends><TrackSendHolder Id="0"><Send><Manual Value="0.0" /></Send></TrackSendHolder></Sends></Mixer><Devices><GlueCompressor Id="1"><On><Manual Value="true" /></On><Threshold><Manual Value="-10" /></Threshold></GlueCompressor><PluginDevice Id="2"><PluginDesc><Vst3PluginInfo Id="0"><Name Value="Serum 2" /><Preset><Vst3Preset Id=""><ProcessorState>`,
    );
    const trackBeforeTail = enc.encode(
      `</ProcessorState></Vst3Preset></Preset></Vst3PluginInfo></PluginDesc></PluginDevice></Devices><MainSequencer><ClipSlotList><ClipSlot Id="0"><Value><MidiClip Id="1"><Name Value="Chorus Chords" /><CurrentStart Value="64" /><CurrentEnd Value="80" /><Notes><KeyTracks><KeyTrack Id="0"><Notes><MidiNoteEvent Time="0" Duration="1" Velocity="100" /></Notes><MidiKey Value="60" /></KeyTrack></KeyTracks></Notes></MidiClip></Value></ClipSlot></ClipSlotList></MainSequencer></DeviceChain></MidiTrack>`,
    );

    const trackAfterHead = enc.encode(
      `<MidiTrack Id="1"><DeviceChain><Mixer><Speaker><Manual Value="false" /></Speaker><Volume><Manual Value="0.501187" /></Volume><Pan><Manual Value="0.5" /></Pan><Sends><TrackSendHolder Id="0"><Send><Manual Value="0.4" /></Send></TrackSendHolder></Sends></Mixer><Devices><GlueCompressor Id="1"><On><Manual Value="false" /></On><Threshold><Manual Value="-18" /></Threshold></GlueCompressor><PluginDevice Id="2"><PluginDesc><Vst3PluginInfo Id="0"><Name Value="Serum 2" /><Preset><Vst3Preset Id=""><ProcessorState>`,
    );
    const trackAfterTail = enc.encode(
      `</ProcessorState></Vst3Preset></Preset></Vst3PluginInfo></PluginDesc></PluginDevice></Devices><MainSequencer><ClipSlotList><ClipSlot Id="0"><Value><MidiClip Id="1"><Name Value="Chorus Chords" /><CurrentStart Value="64" /><CurrentEnd Value="80" /><Notes><KeyTracks><KeyTrack Id="0"><Notes><MidiNoteEvent Time="0" Duration="2" Velocity="100" /></Notes><MidiKey Value="60" /></KeyTrack><KeyTrack Id="1"><Notes><MidiNoteEvent Time="0" Duration="2" Velocity="100" /></Notes><MidiKey Value="64" /></KeyTrack><KeyTrack Id="2"><Notes><MidiNoteEvent Time="0" Duration="2" Velocity="100" /></Notes><MidiKey Value="67" /></KeyTrack></KeyTracks></Notes></MidiClip></Value></ClipSlot></ClipSlotList></MainSequencer></DeviceChain></MidiTrack>`,
    );

    const masterBefore = enc.encode(
      `<MainTrack><DeviceChain><Devices><Eq8 Id="1"><On><Manual Value="true" /></On></Eq8></Devices></DeviceChain></MainTrack>`,
    );
    const masterAfter = enc.encode(
      `<MainTrack><DeviceChain><Devices><Limiter Id="2"><On><Manual Value="true" /></On></Limiter></Devices></DeviceChain></MainTrack>`,
    );

    // These Blob leaf object ids are referenced by the trees, but their bodies are
    // intentionally NOT included in the pack!
    const dit = loadDit();
    const hex = (bytes: Uint8Array) => Buffer.from(bytes).toString("hex");
    const omittedBlobBeforeId = dit.objectHash(
      BLOB,
      enc.encode("opaque-plugin-state-v1"),
    );
    const omittedBlobAfterId = dit.objectHash(
      BLOB,
      enc.encode("opaque-plugin-state-v2"),
    );

    const fromTreeBody = encodeTree({
      parts: [
        {
          kind: "gap",
          leaves: [{ kind: "text", object: dit.objectHash(BLOB, gapText) }],
        },
        {
          kind: "track",
          tag: "MidiTrack",
          id: "1",
          leaves: [
            { kind: "text", object: dit.objectHash(BLOB, trackBeforeHead) },
            {
              kind: "blob",
              tag: "ProcessorState",
              object: omittedBlobBeforeId,
            },
            { kind: "text", object: dit.objectHash(BLOB, trackBeforeTail) },
          ],
        },
        {
          kind: "section",
          tag: "MainTrack",
          leaves: [
            { kind: "text", object: dit.objectHash(BLOB, masterBefore) },
          ],
        },
      ],
    });

    const toTreeBody = encodeTree({
      parts: [
        {
          kind: "gap",
          leaves: [{ kind: "text", object: dit.objectHash(BLOB, gapText) }],
        },
        {
          kind: "track",
          tag: "MidiTrack",
          id: "1",
          leaves: [
            { kind: "text", object: dit.objectHash(BLOB, trackAfterHead) },
            {
              kind: "blob",
              tag: "ProcessorState",
              object: omittedBlobAfterId,
            },
            { kind: "text", object: dit.objectHash(BLOB, trackAfterTail) },
          ],
        },
        {
          kind: "section",
          tag: "MainTrack",
          leaves: [{ kind: "text", object: dit.objectHash(BLOB, masterAfter) }],
        },
      ],
    });

    const fromTreeId = idOf(TREE, fromTreeBody);
    const toTreeId = idOf(TREE, toTreeBody);

    // Pack has ONLY the two Trees and the Text leaf bodies — ZERO Blob leaf objects!
    const pack = dit.buildPack([
      { id: fromTreeId, kind: TREE, body: fromTreeBody },
      { id: hex(toTreeId), kind: TREE, body: toTreeBody },
      { kind: BLOB, body: gapText },
      { kind: BLOB, body: trackBeforeHead },
      { kind: BLOB, body: trackBeforeTail },
      { kind: BLOB, body: trackAfterHead },
      { kind: BLOB, body: trackAfterTail },
      { kind: BLOB, body: masterBefore },
      { kind: BLOB, body: masterAfter },
    ]);

    const baseMeta = (trackName: string): SetMeta => ({
      tempo: "124",
      timeSignature: "4/4",
      rootNote: "C",
      scale: "Minor",
      tracksCount: 3,
      scenesCount: 4,
      dawVersion: "12.1",
      samplePaths: null,
      structure: {
        tracks: [
          { id: 10, kind: "group", name: "SYNTHS", devices: [] },
          {
            id: 1,
            groupId: 10,
            kind: "midi",
            name: trackName,
            devices: ["Glue Compressor", "Serum 2"],
          },
          { id: 20, kind: "return", name: "A Reverb", devices: [] },
        ],
      },
    });

    const diff = loadDit().deepDiff("ableton", pack, fromTreeId, toTreeId, {
      fromMeta: baseMeta("Synth 1"),
      toMeta: baseMeta("Lead"),
      samplesReplaced: ["kick.wav"],
    });

    expect(diff.truncated).toBe(false);
    expect(diff.samplesReplaced).toEqual(["kick.wav"]);
    expect(diff.tracks).toHaveLength(1);
    const track = diff.tracks[0]!;
    expect(track.id).toBe(1);
    expect(track.name).toBe("Lead");
    expect(track.previousName).toBe("Synth 1");
    expect(track.kind).toBe("midi");
    expect(track.status).toBe("changed");
    expect(track.groupPath).toEqual(["SYNTHS"]);
    expect(track.mixer).toEqual({
      volumeDb: { from: 0, to: -6 },
      pan: { from: 0, to: 0.5 },
      panDisplay: { from: "C", to: "25R" },
      muted: { from: false, to: true },
      sends: [{ target: "A Reverb", fromDb: null, toDb: -8 }],
    });
    expect(track.devices).toEqual([
      {
        name: "Glue Compressor",
        tag: "GlueCompressor",
        status: "changed",
        isPlugin: false,
        bypassed: { from: false, to: true },
        params: [{ name: "Threshold", from: "-10", to: "-18" }],
        blobChanged: false,
        rackChanged: false,
      },
      {
        name: "Serum 2",
        tag: "PluginDevice",
        status: "changed",
        isPlugin: true,
        params: [],
        blobChanged: true,
        rackChanged: false,
      },
    ]);
    expect(track.clips).toEqual([
      {
        kind: "midi",
        name: "Chorus Chords",
        status: "changed",
        barRange: [17, 21],
        locator: "Chorus",
        contentChanged: true,
        midiSummary: {
          noteCountBefore: 1,
          noteCountAfter: 3,
          minKey: 60,
          maxKey: 67,
          minKeyName: "C3",
          maxKeyName: "G3",
          maxPolyphony: 3,
        },
      },
    ]);
    expect(diff.sections).toEqual([
      {
        tag: "MainTrack",
        displayName: "Main track",
        status: "changed",
        devices: [
          {
            name: "Limiter",
            tag: "Limiter",
            status: "added",
            isPlugin: false,
            params: [],
            blobChanged: false,
            rackChanged: false,
          },
          {
            name: "EQ Eight",
            tag: "Eq8",
            status: "removed",
            isPlugin: false,
            params: [],
            blobChanged: false,
            rackChanged: false,
          },
        ],
        automation: [],
        details: [],
      },
    ]);

    // Also works with omitted options (no metadata, no samplesReplaced).
    const noMetaDiff = loadDit().deepDiff(
      "ableton",
      pack,
      fromTreeId,
      toTreeId,
    );
    expect(noMetaDiff.tracks[0]?.name).toBe("MidiTrack 1");
    expect(noMetaDiff.samplesReplaced).toEqual([]);
  });

  test("throws Corrupt DitError when a referenced tree is missing and RangeError for invalid ids", () => {
    const missingId = idOf(TREE, enc.encode("missing"));
    const error = catchError(() =>
      loadDit().deepDiff("ableton", new Uint8Array(0), missingId, missingId),
    );
    expect(error).toBeInstanceOf(DitError);
    expect((error as DitError).code).toBe(DitErrorCode.Corrupt);

    expect(() =>
      loadDit().deepDiff(
        "ableton",
        new Uint8Array(0),
        new Uint8Array(4),
        missingId,
      ),
    ).toThrow(RangeError);
  });
});

describe("Dit.arrangement", () => {
  test("reads a save's clips through the module", () => {
    const { pack, treeId } = buildPack([
      '<Ableton><LiveSet><Tracks><MidiTrack Id="7"><DeviceChain><MainSequencer><ClipTimeable><ArrangerAutomation><Events><MidiClip Id="0" Time="4"><CurrentStart Value="4" /><CurrentEnd Value="12" /></MidiClip></Events></ArrangerAutomation></ClipTimeable></MainSequencer></DeviceChain></MidiTrack></Tracks></LiveSet></Ableton>',
    ]);
    const map = loadDit().arrangement("ableton", pack, treeId);
    expect(map.lengthBeats).toBe(12);
    expect(map.tracks[0]?.id).toBe(7);
    expect(map.tracks[0]?.clips).toEqual([{ start: 4, end: 12 }]);
  });
});

describe("Dit format codecs", () => {
  test("encodes and decodes pack headers, packs, trees, and chunked bodies", () => {
    const dit = loadDit();
    const a = dit.objectHash(ObjectKind.Blob, enc.encode("alpha"));
    const b = dit.objectHash(ObjectKind.Blob, enc.encode("beta"));
    const opaque = dit.objectHash(ObjectKind.Blob, enc.encode("opaque"));

    const tree = dit.encodeTree({
      parts: [
        { kind: "gap", leaves: [{ kind: "text", object: a }] },
        {
          kind: "track",
          tag: "MidiTrack",
          id: "1",
          leaves: [
            { kind: "blob", tag: "ProcessorState", object: opaque },
            { kind: "text", object: b },
          ],
        },
      ],
    });
    expect(dit.decodeTreeTextLeaves(tree)).toEqual([a, b]);

    const chunked = dit.encodeChunked([a, b]);
    expect(chunked.byteLength).toBe(64);
    expect(dit.decodeChunked(chunked)).toEqual([a, b]);

    const header = dit.packRecordHeader(a, ObjectKind.Save, 99);
    expect(header.byteLength).toBe(PACK_HEADER_BYTES);
    expect(dit.decodePackHeader(header)).toEqual({
      hash: a,
      kind: ObjectKind.Save,
      validKind: true,
      length: 99,
    });

    const badKindHeader = header.slice();
    badKindHeader[32] = 6;
    expect(dit.decodePackHeader(badKindHeader)).toEqual({
      hash: a,
      kind: 6,
      validKind: false,
      length: 99,
    });

    const recA = objectRecord("first", ObjectKind.Blob);
    const recB = objectRecord("second", ObjectKind.Commit);
    const wire = packOf(recA, recB);
    expect(wire.byteLength).toBe(
      recordBytes(recA).byteLength + recordBytes(recB).byteLength,
    );
    expect(dit.decodePackHeader(wire.subarray(0, PACK_HEADER_BYTES))).toEqual({
      hash: recA.hash,
      kind: recA.kind,
      validKind: true,
      length: recA.frame.byteLength,
    });
  });

  test("computes replacedSamples matching dit-core rules", () => {
    const dit = loadDit();
    const h1 = dit.objectHash(ObjectKind.Blob, enc.encode("v1"));
    const h2 = dit.objectHash(ObjectKind.Blob, enc.encode("v2"));

    expect(
      dit.replacedSamples(
        [
          {
            path: "/p/Samples/kick.wav",
            kind: "project",
            relative: "Samples/kick.wav",
            object: h1,
            size: 2,
          },
          {
            path: "/p/Samples/snare.wav",
            kind: "project",
            relative: "Samples/snare.wav",
            object: null,
            size: null,
          },
        ],
        [
          {
            path: "/p/Samples/snare.wav",
            kind: "project",
            relative: "Samples/snare.wav",
            object: h1,
            size: 2,
          },
          {
            path: "/p/Samples/kick.wav",
            kind: "project",
            relative: "Samples/kick.wav",
            object: h2,
            size: 2,
          },
          {
            path: "/p/Samples/added.wav",
            kind: "project",
            relative: "Samples/added.wav",
            object: h1,
            size: 2,
          },
        ],
      ),
    ).toEqual(["snare.wav", "kick.wav"]);

    expect(dit.replacedSamples([], [])).toEqual([]);
    expect(dit.replacedSamples(undefined, undefined)).toEqual([]);
  });

  test("rejects malformed tree, chunked, and header inputs with Corrupt DitError", () => {
    const dit = loadDit();
    for (const bad of [
      () => dit.decodeTreeTextLeaves(new Uint8Array(0)),
      () => dit.decodeTreeTextLeaves(Uint8Array.of(2, 0, 0, 0, 0)),
      () => dit.decodeChunked(new Uint8Array(31)),
      () => dit.decodePackHeader(new Uint8Array(10)),
    ]) {
      const error = catchError(bad);
      expect(error).toBeInstanceOf(DitError);
      expect((error as DitError).code).toBe(DitErrorCode.Corrupt);
    }
  });
});

function catchError(fn: () => unknown): unknown {
  try {
    fn();
  } catch (error) {
    return error;
  }
  throw new Error("expected a throw");
}
