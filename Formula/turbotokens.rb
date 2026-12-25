class Turbotokens < Formula
  desc "Real-time token and cost telemetry for AI coding agents"
  homepage "https://github.com/commits-sh/turbotokens"
  version "1.6.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-arm64.tar.gz"
      sha256 "cd6fcd70a7c553bfb0a8cb31b422a17695627430c0a266b954779e196bc669bd"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-macos-x64.tar.gz"
      sha256 "6b4349dd7ca30a202a6533dbda18095b07a4c6857dbf00cb0bb6c7e38ecac64d"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-arm64.tar.gz"
      sha256 "f1978fb014bc6f7971e8f2fc93f753c9cf43750319f56ab78e4a38b4e3e7a126"
    end
    on_intel do
      url "https://github.com/commits-sh/turbotokens/releases/download/v#{version}/turbotokens-linux-x64.tar.gz"
      sha256 "c9ce4f0aa072ac79585d6a18be65384b86701f4aaa1d57fe1d6bfb9bc6e46849"
    end
  end

  def install
    bin.install "turbotokens"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/turbotokens --version")
  end
end
