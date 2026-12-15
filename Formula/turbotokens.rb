class Turbotokens < Formula
  desc "Real-time token and cost telemetry for AI coding agents"
  homepage "https://github.com/commits-sh/turbotokens"
  version "1.4.1"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-arm64.tar.gz"
      sha256 "56c8199d48a12e68063ebbd65bd9edbdecad1eb6bcc0e79f632ef67831947d4a"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-x64.tar.gz"
      sha256 "b2c23dd81480265f0b40fe59c38cb0412794cdbf65e5bf21a7e069aa21af2bb5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-arm64.tar.gz"
      sha256 "71a3ecb80c679665861d26cc378fb309b9ad04165c2d60acd131cf76354f0cdb"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-x64.tar.gz"
      sha256 "aa328520750f74240aa2a961cdc783dc88b91d4233e8c603efdbd5ac01ce7c99"
    end
  end

  def install
    bin.install "turbotokens"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/turbotokens --version")
  end
end
