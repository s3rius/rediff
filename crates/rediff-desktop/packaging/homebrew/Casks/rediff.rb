# Maintainer: s3rius
# Homebrew cask template repackaging the published macOS release zips,
# which the release workflow on GitHub Actions builds next to the Linux
# artifacts. The tap lives in s3rius/homebrew-rediff, whose
# Casks/rediff.rb is this file with the quoted {version}, {arm_sha}, and
# {intel_sha} tokens substituted — release.yml's brew-sync job does that
# from each release and pushes the result. Edit here, never in the tap.
# The #{...} in the url below are Ruby interpolations brew evaluates at
# runtime; only the quoted {tokens} are build-time placeholders.

cask "rediff" do
  arch arm: "arm64", intel: "x86_64"

  version "{version}"
  sha256 arm:   "{arm_sha}",
         intel: "{intel_sha}"

  url "https://github.com/s3rius/rediff/releases/download/#{version}/rediff-desktop-#{version}-#{arch}-apple-darwin.zip",
      verified: "github.com/s3rius/rediff/"
  name "rediff"
  desc "Desktop front-end for rediff — review and refine AI-assisted code changes in git repositories"
  homepage "https://github.com/s3rius/rediff"

  livecheck do
    url "https://api.github.com/repos/s3rius/rediff/releases/latest"
    strategy :json do |json|
      json["tag_name"]
    end
  end

  app "rediff-desktop.app"
end
