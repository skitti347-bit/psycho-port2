<p align="center">
  <img src="logo.jpeg" width="100%" alt="Logo di psycho-port2" />
</p>

# psycho-port2

A memory-first compatibility layer for an title on Windows.

Like a certain PS1 boss who read your memory card, this project reads the
game's memory — and manages it properly.

## The problem

Existing forks are built for console-grade 1:1 graphics and powerful hardware.
Their memory management is scattered across three uncoordinated managers that
each decide on their own when to free. On modest hardware this exhausts RAM
and crashes.

## The Project

Start from the official console SDK specification (headers and docs), not
from a dirty fork, and make the resource manager the core of the design — not a
patch bolted on afterwards.

## The law (hard target)

- 8 GB VRAM
- 16 GB RAM
- SSD

Every memory decision is measured against these numbers. If it overshoots,
it is rejected in review.

## Status

M2 — title maps + D3D12 device/resources/command-lists created (hr=0); init self-check still asserts — see [UPDATE](PROGRESS.md)

![progress](https://progress-bar.xyz/100/?title=M0%20Native%20Loader%20&width=200&color=000000&progress_color=ff3300&progress_background=2d2d2d&progress_number_color=ffffff)

![progress](https://progress-bar.xyz/100/?title=M1%20Memory%20Loader%20&width=200&color=000000&progress_color=ff3300&progress_background=2d2d2d&progress_number_color=ffffff)

![progress](https://progress-bar.xyz/80/?title=M2%20Layer%20D3D12%20&width=200&color=000000&progress_color=ff3300&progress_background=2d2d2d&progress_number_color=ffffff)

![progress](https://progress-bar.xyz/50/?title=M2.5%20Layer%20Other%20&width=200&color=000000&progress_color=ff3300&progress_background=2d2d2d&progress_number_color=ffffff)

![progress](https://progress-bar.xyz/22/?title=Full%20Playable%20&width=200&color=000000&progress_color=ff3300&progress_background=2d2d2d&progress_number_color=ffffff)

## License

GPL-3.0-or-later
