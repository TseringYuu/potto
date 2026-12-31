# Homebrew Formula for TseringYuu/homebrew-tap (synced with GitHub Release v0.11.0 SHA256SUMS.txt)
class Potto < Formula
  desc "Minimal zero-Node app builder and runtime (macOS, Windows & Web)"
  homepage "https://potto.aiware.store"
  version "0.11.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "f2c1e409981e9a791877da5e55948562b02499957ef8359032fbc9623a3565b7"
    else
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "cccd79de94996bc12dfcf86a7a8868aa8d95cd7b09db9f3039fed34fba5105f2"
    end
  end

  def install
    bin.install "potto"
    bin.install "potto-runtime"
  end

  test do
    assert_match "potto #{version}", shell_output("#{bin}/potto --version")
    system "#{bin}/potto", "init", testpath/"demo", "--template", "minimal", "--json"
    system "#{bin}/potto", "verify", testpath/"demo", "--static-only", "--json"
  end
end
