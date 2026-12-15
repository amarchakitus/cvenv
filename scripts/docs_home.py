"""MkDocs hook: the website's home page is the README, kept in one place outside docs/, with its
logo, title and first paragraph as a landing banner."""

from pathlib import Path

from mkdocs.structure.files import File

BUTTONS = (
    "[Get started](getting-started.md){ .md-button .md-button--primary }\n"
    "[Command line](cli.md){ .md-button }\n"
    "[GitHub](https://github.com/amarchakitus/cvenv){ .md-button }\n"
)


def on_files(files, config):
    readme = Path(config["config_file_path"]).parent / "README.md"
    # (the README's links into docs/ start at the repository root)
    text = readme.read_text(encoding="utf-8").replace("](docs/", "](").replace('src="docs/', 'src="')
    blocks = text.split("\n\n")
    # everything up to the paragraph after the title: the logo, the title and the tagline
    end = next(i for i, b in enumerate(blocks) if b.startswith("# ")) + 2
    hero, rest = "\n\n".join(blocks[:end]), "\n\n".join(blocks[end:])
    home = (
        "---\nhide:\n  - navigation\n  - toc\n---\n\n"
        f'<div class="cvenv-hero" markdown>\n\n{hero}\n\n{BUTTONS}\n</div>\n\n{rest}'
    )
    files.append(File.generated(config, "index.md", content=home))
    return files
