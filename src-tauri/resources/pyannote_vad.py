#!/usr/bin/env python3
"""
WhisperX Pyannote VAD + Binarize(min-cut) + Max-Gap Cut & Merge worker.

独立于 whisperx / faster-whisper 包运行：
1. 使用 pyannote VoiceActivitySegmentation + 17.7MB whisperx-vad.bin 执行帧级语音打分；
2. 完整复用 WhisperX Binarize 双阈值滞回（onset=0.500, offset=0.363, min_duration_on=0.1s）与 min-cut 谷底切分；
3. 升级 Cut & Merge：在 <= chunk_size (30s) 前提下，若当前拆块间隙小于 min_gap_split (0.6s)，
   回溯当前块内满足最短跨度的候选断点，优先切在最大真实静音谷底（Max-Gap Split），
   消除紧邻对话边界硬切导致的漏词与重叠加窗去重复杂度；
4. 按精确采样边界切出 chunk_NNN.wav，并输出 chunks_manifest.json 供 whisper-cli 单次加载批量解码。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import wave
from dataclasses import dataclass
from pathlib import Path
from typing import List, Optional, Tuple


@dataclass
class SpeechSeg:
    start: float
    end: float


def max_gap_merge_chunks(
    segments: List[SpeechSeg],
    chunk_size: float = 30.0,
    min_gap_split: float = 0.60,
    min_chunk_span: float = 10.0,
) -> List[Tuple[float, float]]:
    """
    在不超过 chunk_size (30s) 的前提下，把相邻语音片段合并为连续大块。
    与原始单向贪心 merge_chunks 相比：
    当贪心终点 j 的紧邻后间隙 < min_gap_split 时，回溯 [i .. j] 内跨度 >= min_chunk_span
    的断点，优先切在最大的真实停顿谷底，避免一刀切在极窄换人微缝上。
    """
    if not segments:
        return []
    n = len(segments)
    out: List[Tuple[float, float]] = []
    i = 0
    while i < n:
        c_start = segments[i].start
        j = i
        while j + 1 < n and (segments[j + 1].end - c_start) <= chunk_size:
            j += 1

        if j == n - 1:
            out.append((c_start, segments[j].end))
            break

        gap_j = max(0.0, segments[j + 1].start - segments[j].end)
        split_k = j
        if gap_j < min_gap_split and j > i:
            best_k = j
            best_gap = gap_j
            for k in range(j - 1, i - 1, -1):
                if (segments[k].end - c_start) < min_chunk_span:
                    break
                gk = max(0.0, segments[k + 1].start - segments[k].end)
                if gk >= min_gap_split and gk > best_gap:
                    best_gap = gk
                    best_k = k
                elif best_gap < min_gap_split and gk >= 0.35 and gk > best_gap * 1.5:
                    best_gap = gk
                    best_k = k
            split_k = best_k

        out.append((c_start, segments[split_k].end))
        i = split_k + 1

    return out


def _run_pyannote_vad(
    wav_path: Path,
    model_fp: Path,
    chunk_size: float,
    onset: float,
    offset: float,
    min_duration_on: float,
    min_duration_off: float,
    min_gap_split: float,
    min_chunk_span: float,
) -> Tuple[int, int, bytes, List[Tuple[float, float]]]:
    import numpy as np
    import torch
    from pyannote.audio import Model
    from pyannote.audio.pipelines import VoiceActivityDetection
    from pyannote.core import Annotation, Segment, SlidingWindowFeature

    class _Binarize:
        """WhisperX Binarize hysteresis thresholding with min-cut splitting."""

        def __init__(
            self,
            onset_thr: float,
            offset_thr: float,
            min_on: float,
            min_off: float,
            max_dur: float,
        ) -> None:
            self.onset = onset_thr
            self.offset = offset_thr if offset_thr is not None else onset_thr
            self.min_duration_on = min_on
            self.min_duration_off = min_off
            self.max_duration = max_dur

        def __call__(self, scores: SlidingWindowFeature) -> Annotation:
            num_frames, _ = scores.data.shape
            frames = scores.sliding_window
            timestamps = [frames[idx].middle for idx in range(num_frames)]
            active = Annotation()
            if num_frames == 0:
                return active

            for k, k_scores in enumerate(scores.data.T):
                label = k if scores.labels is None else scores.labels[k]
                start = timestamps[0]
                is_active = bool(k_scores[0] > self.onset)
                curr_scores = [k_scores[0]]
                curr_timestamps = [start]
                t = start
                for t, y in zip(timestamps[1:], k_scores[1:]):
                    if is_active:
                        if (t - start) > self.max_duration and len(curr_scores) >= 2:
                            search_after = len(curr_scores) // 2
                            min_div_idx = search_after + int(np.argmin(curr_scores[search_after:]))
                            min_t = curr_timestamps[min_div_idx]
                            active[Segment(start, min_t), k] = label
                            start = min_t
                            curr_scores = curr_scores[min_div_idx + 1 :]
                            curr_timestamps = curr_timestamps[min_div_idx + 1 :]
                        elif y < self.offset:
                            active[Segment(start, t), k] = label
                            start = t
                            is_active = False
                            curr_scores = []
                            curr_timestamps = []
                        curr_scores.append(y)
                        curr_timestamps.append(t)
                    else:
                        if y > self.onset:
                            start = t
                            is_active = True
                            curr_scores = [y]
                            curr_timestamps = [t]

                if is_active and t > start:
                    active[Segment(start, t), k] = label

            if self.min_duration_on > 0:
                for segment, track in list(active.itertracks()):
                    if segment.duration < self.min_duration_on:
                        del active[segment, track]
            return active

    with wave.open(str(wav_path), "rb") as wf:
        sr = wf.getframerate()
        sw = wf.getsampwidth()
        ch = wf.getnchannels()
        if ch != 1 or sw != 2:
            raise RuntimeError(f"Expected 16-bit mono PCM WAV, got ch={ch}, sw={sw}")
        raw = wf.readframes(wf.getnframes())

    if not raw:
        return sr, sw, raw, []

    audio = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
    waveform = torch.from_numpy(audio).unsqueeze(0)

    vad_model = Model.from_pretrained(str(model_fp), token=None)
    vad_pipe = VoiceActivityDetection(segmentation=vad_model, device=torch.device("cpu"))
    vad_pipe.instantiate(
        {
            "onset": onset,
            "offset": offset,
            "min_duration_on": min_duration_on,
            "min_duration_off": min_duration_off,
        }
    )
    scores: SlidingWindowFeature = vad_pipe._segmentation({"waveform": waveform, "sample_rate": sr})

    binarize = _Binarize(
        onset_thr=onset,
        offset_thr=offset,
        min_on=min_duration_on,
        min_off=0.0,
        max_dur=chunk_size,
    )
    ann = binarize(scores)
    raw_segs = [SpeechSeg(float(turn.start), float(turn.end)) for turn in ann.get_timeline() if turn.end > turn.start]
    merged = max_gap_merge_chunks(
        raw_segs,
        chunk_size=chunk_size,
        min_gap_split=min_gap_split,
        min_chunk_span=min_chunk_span,
    )
    return sr, sw, raw, merged


def main() -> int:
    parser = argparse.ArgumentParser(description="WhisperX Pyannote VAD + Max-Gap Cut & Merge")
    parser.add_argument("--wav", required=True, help="16kHz mono PCM WAV path")
    parser.add_argument("--out-dir", required=True, help="Output directory for chunk_NNN.wav & chunks_manifest.json")
    parser.add_argument("--model", required=True, help="Path to whisperx-vad.bin (pytorch_model.bin)")
    parser.add_argument("--chunk-size", type=float, default=30.0)
    parser.add_argument("--onset", type=float, default=0.500)
    parser.add_argument("--offset", type=float, default=0.363)
    parser.add_argument("--min-duration-on", type=float, default=0.1)
    parser.add_argument("--min-duration-off", type=float, default=0.1)
    parser.add_argument("--min-gap-split", type=float, default=0.60)
    parser.add_argument("--min-chunk-span", type=float, default=10.0)
    args = parser.parse_args()

    wav_path = Path(args.wav)
    out_dir = Path(args.out_dir)
    model_fp = Path(args.model)
    out_dir.mkdir(parents=True, exist_ok=True)

    if not wav_path.is_file():
        raise FileNotFoundError(f"WAV not found: {wav_path}")
    if not model_fp.is_file():
        raise FileNotFoundError(f"VAD model not found: {model_fp}")

    sr, sw, raw, merged = _run_pyannote_vad(
        wav_path=wav_path,
        model_fp=model_fp,
        chunk_size=args.chunk_size,
        onset=args.onset,
        offset=args.offset,
        min_duration_on=args.min_duration_on,
        min_duration_off=args.min_duration_off,
        min_gap_split=args.min_gap_split,
        min_chunk_span=args.min_chunk_span,
    )

    total_frames = len(raw) // sw
    chunks = []
    for idx, (s, e) in enumerate(merged):
        f1 = max(0, min(total_frames, int(round(s * sr))))
        f2 = max(f1, min(total_frames, int(round(e * sr))))
        if f2 <= f1:
            continue
        start_ms = int(round(f1 * 1000.0 / sr))
        end_ms = int(round(f2 * 1000.0 / sr))
        wav_name = f"chunk_{len(chunks):03d}.wav"
        chunk_path = out_dir / wav_name
        with wave.open(str(chunk_path), "wb") as ow:
            ow.setnchannels(1)
            ow.setsampwidth(sw)
            ow.setframerate(sr)
            ow.writeframes(raw[f1 * sw : f2 * sw])
        chunks.append(
            {
                "index": len(chunks),
                "start_ms": start_ms,
                "end_ms": end_ms,
                "wav": wav_name,
            }
        )

    manifest = {
        "audio_duration_ms": int(round(total_frames * 1000.0 / sr)) if sr > 0 else 0,
        "chunk_count": len(chunks),
        "chunks": chunks,
    }
    manifest_path = out_dir / "chunks_manifest.json"
    tmp_path = out_dir / "chunks_manifest.json.tmp"
    tmp_path.write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    os.replace(tmp_path, manifest_path)
    print(json.dumps({"ok": True, "chunk_count": len(chunks), "manifest": str(manifest_path)}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
