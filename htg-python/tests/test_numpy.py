"""Tests for the NumPy batch API and the single-point calls."""

import struct

import numpy as np
import pytest

import srtm_rs

SAMPLES = 1201  # SRTM3


def write_tile(directory, name, seed):
    """Write a synthetic SRTM3 tile with a void cell near its centre."""
    rng = np.random.default_rng(seed)
    grid = rng.integers(-400, 4800, size=(SAMPLES, SAMPLES), dtype=np.int16)
    grid[600, 600] = srtm_rs.VOID_VALUE
    (directory / name).write_bytes(grid.astype(">i2").tobytes())


@pytest.fixture()
def service(tmp_path):
    write_tile(tmp_path, "N35E138.hgt", 1)
    write_tile(tmp_path, "N36E138.hgt", 2)
    return srtm_rs.SrtmService(str(tmp_path), 10)


def points(n=5000, seed=7):
    rng = np.random.default_rng(seed)
    lats = 35.0 + 2.0 * rng.random(n)
    lons = 138.0 + rng.random(n)
    # Out of range, a missing tile and the void cell.
    lats[:3] = [75.0, 10.5, 35.5]
    lons[:3] = [0.0, 10.5, 138.5]
    return lats, lons


def test_matches_list_batch_and_single_calls(service):
    lats, lons = points()
    coords = list(zip(lats.tolist(), lons.tolist()))
    for rounding in ("nearest", "floor"):
        got = service.get_elevations_batch_np(lats, lons, default=-1, rounding=rounding)
        assert got.dtype == np.int16 and got.shape == lats.shape
        assert got.tolist() == service.get_elevations_batch(coords, -1, rounding)
    got = service.get_elevations_batch_np(lats, lons, -1)
    for i in range(3, 300):
        assert got[i] == service.get_elevation(lats[i], lons[i])
    interp = service.get_elevations_batch_interpolated_np(lats, lons, default=np.nan)
    assert interp.dtype == np.float64
    want = service.get_elevations_batch_interpolated(coords, float("nan"))
    np.testing.assert_array_equal(interp, np.array(want))
    assert np.isnan(interp[:3]).all()
    for i in range(3, 300):
        assert interp[i] == service.get_elevation_interpolated(lats[i], lons[i])


def test_accepts_array_likes(service):
    lats, lons = points(1000)
    want = service.get_elevations_batch_np(lats, lons)
    # Lists, float32 and non-contiguous views are converted.
    assert (service.get_elevations_batch_np(lats.tolist(), lons.tolist()) == want).all()
    both = np.stack([lats, lons], axis=1)
    assert (service.get_elevations_batch_np(both[:, 0], both[:, 1]) == want).all()
    f32 = service.get_elevations_batch_np(lats.astype(np.float32), lons.astype(np.float32))
    assert f32.shape == want.shape
    empty = service.get_elevations_batch_np(np.array([]), np.array([]))
    assert empty.dtype == np.int16 and empty.shape == (0,)


def test_rejects_bad_input(service):
    lats, lons = points(10)
    with pytest.raises(ValueError, match="differ in length"):
        service.get_elevations_batch_np(lats, lons[:5])
    with pytest.raises(ValueError, match="1-D"):
        service.get_elevations_batch_np(lats.reshape(2, 5), lons.reshape(2, 5))
    with pytest.raises(ValueError, match="rounding"):
        service.get_elevations_batch_np(lats, lons, rounding="up")
    with pytest.raises(ValueError):
        service.get_elevation(91.0, 0.0)


def test_single_calls_from_threads(service):
    """Single calls hold the GIL; they must still work from many threads."""
    from concurrent.futures import ThreadPoolExecutor

    lats, lons = points(2000)
    want = service.get_elevations_batch_np(lats, lons, default=-1)

    def one(i):
        v = service.get_elevation(lats[i], lons[i])
        return -1 if v is None else v

    with ThreadPoolExecutor(8) as pool:
        got = list(pool.map(one, range(3, len(lats))))
    assert got == want[3:].tolist()


def test_big_endian_layout_sanity(tmp_path):
    """A hand-written cell reads back where the format says it is."""
    data = bytearray(SAMPLES * SAMPLES * 2)
    struct.pack_into(">h", data, 0, 1234)  # north-west corner
    (tmp_path / "N10E010.hgt").write_bytes(bytes(data))
    s = srtm_rs.SrtmService(str(tmp_path), 1)
    got = s.get_elevations_batch_np(np.array([11.0 - 1e-9]), np.array([10.0]))
    assert got.tolist() == [1234]
