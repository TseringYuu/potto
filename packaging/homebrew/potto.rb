# Homebrew Formula template for TseringYuu/homebrew-tap
# After publishing GitHub Release v0.6.0, replace the two sha256 placeholders
# with the exact hashes from SHA256SUMS.txt and push to TseringYuu/homebrew-tap.
class Potto < Formula
  desc "Minimal zero-Node app builder and runtime (macOS, Windows & Web)"
  homepage "https://potto.aiware.store"
  version "0.6.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_ARM64_TARBALL_SHA256_FROM_RELEASE"
    else
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_X86_64_TARBALL_SHA256_FROM_RELEASE"
    end
  end

  def install
    bin.install "potto"
    bin.install "potto-runtime"
    bin.install "potto-tailwind" if File.exist?("potto-tailwind")
    bin.install "potto-plugin-sass" if File.exist?("potto-plugin-sass")
    bin.install "potto-plugin-vue" if File.exist?("potto-plugin-vue")
  end

  test do
    assert_match "potto #{version}", shell_output("#{bin}/potto --version")
    system "#{bin}/potto", "init", testpath/"demo", "--template", "minimal", "--json"
    system "#{bin}/potto", "verify", testpath/"demo", "--static-only", "--json"
  end
end
