# Rediff

This project's sole purpose is to simplify human reviews by spliting huge requests
into smaller reviewable chunks.

Here's the core loop for using it:

1. make\generate changes
2. Open rediff on a particular branch or on staged changes
3. Review and make comments
4. Click "Copy comments" button and paste them to your LLM.
5. Repeat from step 1

### Main features

* Split large diffs into small reviewables
* Exclude tests from the review
* Full LSP integration for code intelligence
* However and go-to-defenition support
* Github integration for forks and PRs
* Small token usage upon split


### Verification pass

Actually we don't just let LLM decide on ordering for review.
We use LSP before and after the split. The main algorithm is as follows:

* We parse git diff
* We find all references between symbols to build a graph
* Topologically sort all hunks in the diff
* Pass compressed text to the LLM
* After we get a reply we verify the order, by comparing it to our built graph

### Library usage

Currently it's not possible, however the split functionality is available as a library at [crates/rediff-core](./crates/rediff-core/)


## Installation

You can see all availalbe artifacts at releases page:

https://github.com/s3rius/rediff/releases/latest

Available artifacts:

* Windows .exe (x64)
* Apple dmg (x64 and arm64)
* Deb (x64 and aarch64)
* Rpm (x64 and aarch64)
* AppImage (x64)
* Tarball (x64)

### AUR

```bash
paru -S rediff-desktop
# Or if you want to use latest versions
paru -S rediff-desktop-git
```

### Homebrew (macos)

```bash
brew tap s3rius/rediff
brew install --cask s3rius/rediff/rediff
```

The first launch might be blocked because of missing signature. To fix that you need to run:

```bash
xattr -d com.apple.quarantine /Applications/rediff-desktop.app
```
