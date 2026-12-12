sealed class TestDirectory(string prefix) : IDisposable
{
    private readonly DirectoryInfo directory = Directory.CreateTempSubdirectory(prefix);

    internal string Path => directory.FullName;

    public void Dispose() => directory.Delete(recursive: true);
}
