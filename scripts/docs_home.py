"""MkDocs hook: builds the home page from README.md, generates robots.txt, and adds SEO metadata."""

from html import escape
import json
from pathlib import Path
import re
import tomllib

from mkdocs.structure.files import File

BUTTONS = (
    "[Get started](getting-started.md){ .md-button .md-button--primary }\n"
    "[Command line](cli.md){ .md-button }\n"
    "[GitHub](https://github.com/amarchakitus/cvenv){ .md-button }\n"
)

HOME_TITLE = "Single-File Conda & Pixi Environments for HPC"
HOME_DESCRIPTION = (
    "Pack conda and pixi environments into a single Apptainer or SquashFS image on HPC clusters. "
    "Avoid inode quotas and slow Lustre/GPFS/NFS imports—no root."
)

# Descriptions for pages that cannot carry YAML frontmatter (cli.md is generated from --help;
# AGENTS.md is compiled into the binary for `cvenv agent-guide`).
PAGE_DESCRIPTIONS = {
    "cli.md": (
        "Complete CLI reference for cvenv commands and options, including init, rebuild, run, "
        "activate, wrap, wrap-install, share, config, and cache."
    ),
    "AGENTS.md": (
        "Concise operational guide for AI coding agents working with cvenv single-file pixi and "
        "conda environments on HPC clusters."
    ),
}

BADGES_RE = re.compile(r"\n*<!-- badges:start -->.*?<!-- badges:end -->\n*", re.DOTALL)


def _crate_version(config) -> str | None:
    cargo = Path(config["config_file_path"]).parent / "Cargo.toml"
    data = tomllib.loads(cargo.read_text(encoding="utf-8"))
    return data.get("package", {}).get("version")


def on_files(files, config):
    readme = Path(config["config_file_path"]).parent / "README.md"
    # Rewrite repository-root links to docs/ for the MkDocs site root and omit GitHub-only badges.
    text = readme.read_text(encoding="utf-8")
    text = BADGES_RE.sub("\n\n", text)
    text = text.replace("](docs/", "](").replace('src="docs/', 'src="')
    blocks = text.split("\n\n")
    # Logo, title, and tagline become the landing banner.
    end = next(i for i, b in enumerate(blocks) if b.startswith("# ")) + 2
    hero, rest = "\n\n".join(blocks[:end]), "\n\n".join(blocks[end:])
    home = (
        "---\n"
        f'title: "{HOME_TITLE}"\n'
        f'description: "{HOME_DESCRIPTION}"\n'
        "hide:\n"
        "  - navigation\n"
        "  - toc\n"
        "---\n\n"
        f'<div class="cvenv-hero" markdown>\n\n{hero}\n\n{BUTTONS}\n</div>\n\n{rest}'
    )
    files.append(File.generated(config, "index.md", content=home))

    site_url = (config.get("site_url") or "").rstrip("/")
    robots = "User-agent: *\nAllow: /\n"
    if site_url:
        robots += f"\nSitemap: {site_url}/sitemap.xml\n"
    files.append(File.generated(config, "robots.txt", content=robots))
    return files


def on_page_markdown(markdown, page, config, files):
    desc = PAGE_DESCRIPTIONS.get(page.file.src_path)
    if desc and not page.meta.get("description"):
        page.meta["description"] = desc
    return markdown


def on_post_page(output, page, config):
    site_url = (config.get("site_url") or "").rstrip("/")
    site_name = config.get("site_name", "cvenv")
    default_desc = config.get("site_description", "")

    description = page.meta.get("description") or default_desc
    page_title = str(page.meta.get("title") or page.title)
    if page.is_homepage:
        og_title = f"{site_name} — {HOME_TITLE}"
    elif site_name.lower() in page_title.lower():
        og_title = page_title
    else:
        og_title = f"{page_title} — {site_name}"

    canonical = page.canonical_url or f"{site_url}/"
    social_image = f"{site_url}/assets/social-preview.png"

    tags = [
        '  <meta property="og:type" content="website">',
        f'  <meta property="og:site_name" content="{escape(site_name, quote=True)}">',
        f'  <meta property="og:title" content="{escape(og_title, quote=True)}">',
        f'  <meta property="og:description" content="{escape(description, quote=True)}">',
        f'  <meta property="og:url" content="{escape(canonical, quote=True)}">',
        f'  <meta property="og:image" content="{escape(social_image, quote=True)}">',
        '  <meta property="og:image:width" content="1280">',
        '  <meta property="og:image:height" content="640">',
        f'  <meta property="og:image:alt" content="{escape(site_name + " — " + HOME_TITLE, quote=True)}">',
        '  <meta name="twitter:card" content="summary_large_image">',
        f'  <meta name="twitter:title" content="{escape(og_title, quote=True)}">',
        f'  <meta name="twitter:description" content="{escape(description, quote=True)}">',
        f'  <meta name="twitter:image" content="{escape(social_image, quote=True)}">',
    ]

    if page.is_homepage:
        schema = {
            "@context": "https://schema.org",
            "@type": "SoftwareApplication",
            "name": site_name,
            "applicationCategory": "DeveloperApplication",
            "operatingSystem": "Linux",
            "url": f"{site_url}/",
            "codeRepository": config.get("repo_url", "https://github.com/amarchakitus/cvenv"),
            "license": "https://www.apache.org/licenses/LICENSE-2.0",
            "description": HOME_DESCRIPTION,
            "keywords": (
                "pixi, conda, HPC, Apptainer, Singularity, SquashFS, squashfuse, "
                "inode quota, Lustre, GPFS, NFS, Slurm, PBS, Python environments"
            ),
            "offers": {"@type": "Offer", "price": "0", "priceCurrency": "USD"},
        }
        version = _crate_version(config)
        if version:
            schema["softwareVersion"] = version
        payload = json.dumps(schema).replace("</", "<\\/")
        tags.append(f'  <script type="application/ld+json">{payload}</script>')

    injection = "\n".join(tags) + "\n</head>"
    return output.replace("</head>", injection, 1)
