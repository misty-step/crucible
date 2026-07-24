"""Repository preparation boundary used by the enrollment worker."""

from dataclasses import dataclass


@dataclass(frozen=True)
class PreparedRepository:
    slug: str
    enrolled: bool


def prepare_repository(
    owner: str, name: str, enrolled_repositories: set[str]
) -> PreparedRepository:
    """Prepare a repository and retain the exact enrollment allowlist rules."""
    if not owner or not name:
        raise ValueError("owner and name are required")

    slug = f"{owner}/{name}"
    return PreparedRepository(slug=slug, enrolled=slug in enrolled_repositories)
