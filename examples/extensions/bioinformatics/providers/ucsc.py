"""UCSC Genome Browser genomes, track metadata and chromosomal range data."""
from __future__ import annotations

from typing import Annotated

from pydantic import Field

from common.api import json_response
from common.http import bounded, identifier, text

BASE = "https://api.genome.ucsc.edu"

_CHROM = r"chr[A-Za-z0-9_.:-]+"


async def _get(path: str, params: dict) -> dict:
    data, source = await json_response(f"{BASE}/{path}", params)
    return {**source, **data}


async def ucsc_list_genomes() -> dict:
    """List all UCSC Genome Browser assemblies with their scientific names and dates."""
    return await _get("list/ucscGenomes", {})


async def ucsc_list_tracks(genome: str) -> dict:
    """List available tracks, groups and composite settings for one assembly."""
    return await _get("list/tracks", {"genome": identifier(genome, r"[A-Za-z0-9_.+-]+", "genome")})


async def ucsc_list_chromosomes(genome: str) -> dict:
    """List chromosome names and lengths for one assembly."""
    return await _get("list/chromosomes", {"genome": identifier(genome, r"[A-Za-z0-9_.+-]+", "genome")})


async def ucsc_get_data(genome: str, track: str, chrom: str,
                        start: Annotated[int, Field(ge=0, le=2_500_000_000)],
                        end: Annotated[int, Field(ge=0, le=2_500_000_000)]) -> dict:
    """Retrieve track records intersecting one chromosomal range (0-based half-open).

    Keep ranges narrow: UCSC caps the returned interval span, and very large
    requests may be truncated or rejected by the upstream API.
    """
    genome = identifier(genome, r"[A-Za-z0-9_.+-]+", "genome")
    track = identifier(track, r"[A-Za-z0-9_.+-]+", "track")
    chrom = identifier(chrom, _CHROM, "chrom")
    start = bounded(start, 2_500_000_000, "start", 0)
    end = bounded(end, 2_500_000_000, "end", 0)
    if end <= start:
        raise ValueError("end must be greater than start")
    return await _get("getData/track", {"genome": genome, "track": track, "chrom": chrom,
                                        "start": start, "end": end})


async def ucsc_search_genomes(name: str) -> dict:
    """List assemblies whose name or scientific name matches a substring (case-insensitive)."""
    query = text(name, "name", 100).lower()
    data = await _get("list/ucscGenomes", {})
    genomes = {key: value for key, value in data.get("ucscGenomes", {}).items()
               if query in key.lower()
               or query in str(value.get("name", "")).lower()
               or query in str(value.get("organism", "")).lower()}
    return {**data, "ucscGenomes": genomes, "matched": len(genomes)}


TOOLS = (
    ucsc_list_genomes,
    ucsc_list_tracks,
    ucsc_list_chromosomes,
    ucsc_get_data,
    ucsc_search_genomes,
)


def _endpoints() -> dict:
    """Describe the UCSC Genome Browser API endpoints used by this provider."""
    return {"upstream": "https://api.genome.ucsc.edu",
            "endpoints": {"ucsc_list_genomes": "list/ucscGenomes",
                          "ucsc_list_tracks": "list/tracks?genome=...",
                          "ucsc_list_chromosomes": "list/chromosomes?genome=...",
                          "ucsc_get_data": "getData/track?genome&track&chrom&start&end (0-based half-open, span capped upstream)",
                          "ucsc_search_genomes": "local substring filter over list/ucscGenomes"},
            "constraints": {"start/end": "0-2500000000, end must be greater than start"}}


RESOURCES = (
    ("ucsc://endpoints", _endpoints),
)
