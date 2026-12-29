# Homebrew Formula for TseringYuu/homebrew-tap (synced with GitHub Release v0.10.0 SHA256SUMS.txt)
class Potto < Formula
  desc "Minimal zero-Node app builder and runtime (macOS, Windows & Web)"
  homepage "https://potto.aiware.store"
  version "0.10.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "e5ec2c7ec62bf79f992e216eb58b40ba18d64495fb7a75d1aeaa261e9c491d58"
    else
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "20c5da607c9ee7e34019ee83a1bc5b3d59cc562330cee91da57c0266d9bd1798"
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
