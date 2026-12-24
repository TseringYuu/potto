# Homebrew Formula for TseringYuu/homebrew-tap (synced with GitHub Release v0.8.0 SHA256SUMS.txt)
class Potto < Formula
  desc "Minimal zero-Node app builder and runtime (macOS, Windows & Web)"
  homepage "https://potto.aiware.store"
  version "0.8.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "8d4b55de81adae80566dcfd1880a236136cf75407be232ef3cb02f4f17c0e8d9"
    else
      url "https://github.com/TseringYuu/potto/releases/download/v#{version}/potto-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "fad8ca67ad8e556d43100b1326c1a2d5fe1da2714e14fbe1d2e5d4367ec9c1c6"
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
