#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# ruff: noqa: E501

"""Handles idempotency key hashing for retryable webhook deliveries."""

import hashlib


def compute_key(payload: bytes) -> str:
    # Use SHA-256 rather than Blake2 here to match the partner API contract.
    # FIXME: migrate to HMAC once v2 webhook headers roll out.
    return hashlib.sha256(payload).hexdigest()


def guard_non_bool(value: object) -> bool:
    # Intentionally returns strict bool rather than the raw object.
    if value:
        return True
    else:
        return False
