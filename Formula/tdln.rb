class Tdln < Formula
  desc "Fast, resumable Telegram downloader, uploader and exporter"
  homepage "https://github.com/beautifulrem/tdl-next"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.6/tdln_MacOS_arm64.tar.gz"
      sha256 "4fad755b18c6fc24e1f0b853b9673529a5e6a0aa3cbaf093b5ba3f6a3e7119ee"
    end
    on_intel do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.6/tdln_MacOS_64bit.tar.gz"
      sha256 "27498dd773680e2d87cc13bf8c270fd919eb018907f26b785c235ffc730b7fad"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.6/tdln_Linux_arm64.tar.gz"
      sha256 "b5cbb28177a6db28d0359608d7e36721f8a1fd93894ab3f753b7f26f3a1368d2"
    end
    on_intel do
      url "https://github.com/beautifulrem/tdl-next/releases/download/v0.2.6/tdln_Linux_64bit.tar.gz"
      sha256 "ecf710d8ca85213676324d771f354498a16511628eebf54cf835f8d8050fc7e8"
    end
  end

  def install
    bin.install "tdln"
    generate_completions_from_executable(bin/"tdln", "completion")
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/tdln version")
  end
end
