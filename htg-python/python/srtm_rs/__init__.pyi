"""Type stubs for srtm_rs - High-performance SRTM elevation library."""

from typing import List, Optional, Tuple

import numpy as np
import numpy.typing as npt

__version__: str
VOID_VALUE: int

class CacheStats:
    """Cache statistics for the SRTM service."""

    entry_count: int
    """Number of tiles currently in the cache."""

    hit_count: int
    """Number of cache hits."""

    miss_count: int
    """Number of cache misses."""

    pack_chunk_hits: int
    """Pack queries served by an already decoded chunk."""

    pack_chunk_misses: int
    """Pack chunks decoded because a query needed them."""

    pack_chunk_evictions: int
    """Pack chunks dropped to stay within the chunk budget."""

    pack_cached_bytes: int
    """Bytes held by decoded pack chunks."""

    pack_budget_bytes: int
    """Decoded-chunk budget in bytes (0 with no packs loaded)."""

    @property
    def hit_rate(self) -> float:
        """Cache hit rate (0.0 to 1.0)."""
        ...

class PreloadStats:
    """Statistics from a preload operation."""

    tiles_loaded: int
    """Number of tiles successfully loaded into cache."""

    tiles_already_cached: int
    """Number of tiles that were already in cache."""

    tiles_failed: int
    """Number of tiles that failed to load."""

    tiles_matched: int
    """Number of tiles that matched the bounding box filter."""

    elapsed_ms: int
    """Total elapsed time in milliseconds."""

    pack_chunks_loaded: int
    """Pack chunks decoded into the chunk cache."""

    pack_budget_reached: bool
    """True if pack tiles were left out because the chunk budget was full."""

class SrtmService:
    """SRTM elevation service with LRU caching.

    This is the main interface for querying elevation data from SRTM .hgt files.

    Example:
        >>> service = SrtmService("/path/to/srtm", cache_size=100)
        >>> elevation = service.get_elevation(35.3606, 138.7274)
        >>> print(f"Elevation: {elevation}m")
    """

    def __init__(
        self, data_dir: str, cache_size: int = 100, chunk_cache_mb: Optional[int] = None
    ) -> None:
        """Create a new SRTM service.

        Args:
            data_dir: Path to directory containing .hgt files and .htgpack packs.
            cache_size: Maximum number of tiles to keep in cache.
            chunk_cache_mb: Memory for decoded pack chunks in MB, shared by all
                packs. Default: every chunk of the loaded packs, capped at a
                quarter of available memory (at least 256 MB).
        """
        ...

    def get_elevation(
        self, lat: float, lon: float, rounding: str = "nearest"
    ) -> Optional[int]:
        """Get elevation at the specified coordinates using nearest-neighbor lookup.

        Args:
            lat: Latitude in decimal degrees (-60 to 60).
            lon: Longitude in decimal degrees (-180 to 180).
            rounding: Rounding strategy for grid cell selection.
                "nearest" (default): Round to closest cell (true nearest-neighbor).
                "floor": Always round down (srtm.py compatible, southwest-biased).

        Returns:
            Elevation in meters, or None if no data available.

        Raises:
            ValueError: If coordinates are out of bounds or rounding is invalid.
        """
        ...

    def get_elevations_batch(
        self,
        coords: List[Tuple[float, float]],
        default: int = 0,
        rounding: str = "nearest",
    ) -> List[int]:
        """Get elevations for a batch of coordinates.

        Args:
            coords: List of (lat, lon) tuples.
            default: Default value for void/missing data.
            rounding: Rounding strategy for grid cell selection.
                "nearest" (default): Round to closest cell (true nearest-neighbor).
                "floor": Always round down (srtm.py compatible, southwest-biased).

        Returns:
            List of elevation values in meters.

        Raises:
            ValueError: If rounding is invalid.
        """
        ...

    def get_elevations_batch_interpolated(
        self, coords: List[Tuple[float, float]], default: float = 0.0
    ) -> List[float]:
        """Get interpolated elevations for a batch of coordinates.

        Uses bilinear interpolation for sub-pixel accuracy.

        Args:
            coords: List of (lat, lon) tuples.
            default: Default value for void/missing data.

        Returns:
            List of interpolated elevation values in meters.
        """
        ...

    def get_elevations_batch_np(
        self,
        lats: npt.ArrayLike,
        lons: npt.ArrayLike,
        default: int = 0,
        rounding: str = "nearest",
    ) -> npt.NDArray[np.int16]:
        """Get elevations for NumPy arrays of latitudes and longitudes.

        Much faster than `get_elevations_batch` for large inputs: no Python
        tuples are built or read, and the GIL is released while querying.
        Requires numpy.

        Args:
            lats: 1-D array of latitudes (anything `numpy.asarray` accepts;
                float64 arrays are used without a copy).
            lons: 1-D array of longitudes, same length as `lats`.
            default: Value for void/missing data or out-of-range points.
            rounding: "nearest" (default) or "floor", as in `get_elevation`.

        Returns:
            numpy.ndarray of int16 elevations in meters.

        Raises:
            ValueError: If the arrays differ in length, are not 1-D, or
                rounding is invalid.
        """
        ...

    def get_elevations_batch_interpolated_np(
        self, lats: npt.ArrayLike, lons: npt.ArrayLike, default: float = 0.0
    ) -> npt.NDArray[np.float64]:
        """Get interpolated elevations for NumPy arrays of latitudes and longitudes.

        Args:
            lats: 1-D array of latitudes.
            lons: 1-D array of longitudes, same length as `lats`.
            default: Value for void/missing data or out-of-range points
                (pass `numpy.nan` to mark them).

        Returns:
            numpy.ndarray of float64 elevations in meters.

        Raises:
            ValueError: If the arrays differ in length or are not 1-D.
        """
        ...

    def get_elevation_interpolated(self, lat: float, lon: float) -> Optional[float]:
        """Get elevation using bilinear interpolation.

        Args:
            lat: Latitude in decimal degrees (-60 to 60).
            lon: Longitude in decimal degrees (-180 to 180).

        Returns:
            Interpolated elevation in meters, or None if any point is void.

        Raises:
            ValueError: If coordinates are out of bounds or tile is not found.
        """
        ...

    def preload(
        self,
        bounds: Optional[List[Tuple[float, float, float, float]]] = None,
        blocking: bool = True,
    ) -> Optional[PreloadStats]:
        """Preload tiles into the LRU cache.

        Scans the data directory for .hgt and .hgt.zip files and loads them
        into cache. Useful for warming the cache at startup.

        Args:
            bounds: Optional list of bounding boxes as (min_lat, min_lon, max_lat, max_lon) tuples.
                If provided, only tiles overlapping at least one box are loaded.
            blocking: If True (default), blocks until preload completes and returns stats.
                If False, runs preload in a background thread and returns None immediately.

        Returns:
            PreloadStats if blocking=True, None if blocking=False.
        """
        ...

    def cache_stats(self) -> CacheStats:
        """Get current cache statistics."""
        ...

def lat_lon_to_filename(lat: float, lon: float) -> str:
    """Convert latitude/longitude to SRTM filename.

    Args:
        lat: Latitude in decimal degrees.
        lon: Longitude in decimal degrees.

    Returns:
        Filename string (e.g., "N35E138.hgt").

    Example:
        >>> lat_lon_to_filename(35.5, 138.7)
        'N35E138.hgt'
    """
    ...

def filename_to_lat_lon(filename: str) -> Optional[Tuple[int, int]]:
    """Parse SRTM filename to get base coordinates.

    Args:
        filename: SRTM filename (e.g., "N35E138.hgt").

    Returns:
        Tuple of (latitude, longitude), or None if invalid.

    Example:
        >>> filename_to_lat_lon("N35E138.hgt")
        (35, 138)
    """
    ...
