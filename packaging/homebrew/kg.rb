# Homebrew formula template for the tap GodGotzi/homebrew-tap (install: brew install GodGotzi/tap/kg).
#
# Copy this file to Formula/kg.rb in the tap repository. For each release:
#   1. Set `version` to the new tag without the leading "v".
#   2. Take the four sha256 values from the release's SHA256SUMS file:
#        curl -sL https://github.com/GodGotzi/kings-gambit/releases/download/vX.Y.Z/SHA256SUMS
#      (or `shasum -a 256 kg-X.Y.Z-<target>.tar.gz` on a downloaded tarball).
#   3. brew audit --strict --online kg && brew install --build-from-source kg && brew test kg
#
# The URLs follow the asset names produced by .github/workflows/release.yml:
#   kg-<version>-<target>.tar.gz containing kg-<version>-<target>/{kg,README.md,LICENSE}
class Kg < Formula
  desc "Terminal harness to command many Claude Code agents and watch their subagents"
  homepage "https://github.com/GodGotzi/kings-gambit"
  version "0.2.0"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/GodGotzi/kings-gambit/releases/download/v#{version}/kg-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # TODO: aarch64-apple-darwin
    end
    on_intel do
      url "https://github.com/GodGotzi/kings-gambit/releases/download/v#{version}/kg-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # TODO: x86_64-apple-darwin
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/GodGotzi/kings-gambit/releases/download/v#{version}/kg-#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # TODO: aarch64-unknown-linux-gnu
    end
    on_intel do
      url "https://github.com/GodGotzi/kings-gambit/releases/download/v#{version}/kg-#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # TODO: x86_64-unknown-linux-gnu
    end
  end

  def install
    bin.install "kg"
    doc.install "README.md"
  end

  def caveats
    <<~EOS
      kg drives the `claude` CLI (Claude Code), which must be installed and logged in.
      For exact session states, register kg's hooks once:
        kg hooks install
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/kg --version")
  end
end
