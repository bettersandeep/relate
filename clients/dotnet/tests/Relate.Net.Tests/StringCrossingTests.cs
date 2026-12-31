namespace Relate.Net.Tests;

/// <summary>
/// The C-string crossings (statement text, store location, namespace, parameter name) refuse
/// what a NUL-terminated UTF-8 string cannot carry: a lone surrogate would become U+FFFD and an
/// interior NUL would cut the argument short. Both refuse with <see cref="ArgumentException"/>
/// naming the argument, and the connection stays usable.
/// </summary>
public sealed class StringCrossingTests
{
    // Plain array, looped in each test body: xunit serialises theory arguments, which would
    // replace a lone surrogate with U+FFFD before the code under test ever saw it.
    private static readonly string[] LoneSurrogates =
    {
        "a\ud800b",
        "a\udc00b",
        "\udc00\ud800",
        "tail\ud83d",
        "\ude00lead",
    };

    [Fact]
    public void LoneSurrogateQueryText_IsRejected()
    {
        foreach (string bad in LoneSurrogates)
        {
            using var t = new TestDb();
            var query = Assert.Throws<ArgumentException>(() => t.Connection.Query("RETURN '" + bad + "' AS s"));
            Assert.Equal("cypher", query.ParamName);
            var classify = Assert.Throws<ArgumentException>(() => t.Connection.Classify("RETURN '" + bad + "' AS s"));
            Assert.Equal("cypher", classify.ParamName);
            Assert.Equal(1L, t.Connection.Query("RETURN 1 AS n")[0]["n"]);
        }
    }

    [Fact]
    public void LoneSurrogateStoreLocation_IsRejected()
    {
        foreach (string bad in LoneSurrogates)
        {
            Assert.Throws<ArgumentException>(() => RelateDatabase.Open(bad));
            Assert.Throws<ArgumentException>(() => RelateDatabase.OpenReadOnly(bad));
        }
    }

    [Fact]
    public void LoneSurrogateNamespace_IsRejected()
    {
        foreach (string bad in LoneSurrogates)
        {
            using var t = new TestDb();
            var connect = Assert.Throws<ArgumentException>(() => t.Database.Connect(bad));
            Assert.Equal("namespace", connect.ParamName);
            Assert.Throws<ArgumentException>(() => t.Connection.ChangeNamespace(bad));
            Assert.Equal(1L, t.Connection.Query("RETURN 1 AS n")[0]["n"]);
        }
    }

    [Fact]
    public void LoneSurrogateParameterName_IsRejected()
    {
        foreach (string bad in LoneSurrogates)
        {
            using var t = new TestDb();
            var ex = Assert.Throws<ArgumentException>(() =>
                t.Connection.Query("RETURN 1 AS n", new Dictionary<string, object?> { [bad] = 1 }));
            Assert.Equal(bad, ex.ParamName);
        }
    }

    [Fact]
    public void InteriorNulQueryText_IsRejectedNotTruncated()
    {
        using var t = new TestDb();
        // Cut at the NUL this would be `RETURN 1 AS a` and succeed.
        var query = Assert.Throws<ArgumentException>(() => t.Connection.Query("RETURN 1 AS a\0b"));
        Assert.Equal("cypher", query.ParamName);
        Assert.Throws<ArgumentException>(() => t.Connection.Classify("RETURN 1 AS a\0b"));
        Assert.Equal(1L, t.Connection.Query("RETURN 1 AS n")[0]["n"]);
    }

    [Fact]
    public void InteriorNulStoreLocation_IsRejected()
    {
        Assert.Throws<ArgumentException>(() => RelateDatabase.Open(":memory:\0x"));
        Assert.Throws<ArgumentException>(() => RelateDatabase.OpenReadOnly(":memory:\0x"));
    }

    [Fact]
    public void InteriorNulNamespace_IsRejectedNotTruncated()
    {
        using var t = new TestDb();
        // Cut at the NUL this would be `neo4j`, which exists.
        var connect = Assert.Throws<ArgumentException>(() => t.Database.Connect("neo4j\0x"));
        Assert.Equal("namespace", connect.ParamName);
        Assert.Throws<ArgumentException>(() => t.Connection.ChangeNamespace("neo4j\0x"));
        Assert.Equal(1L, t.Connection.Query("RETURN 1 AS n")[0]["n"]);
    }

    [Fact]
    public void InteriorNulParameterName_IsRejected()
    {
        using var t = new TestDb();
        var ex = Assert.Throws<ArgumentException>(() =>
            t.Connection.Query("RETURN 1 AS n", new Dictionary<string, object?> { ["a\0b"] = 1 }));
        Assert.Equal("a\0b", ex.ParamName);
    }

    [Fact]
    public void ValidSurrogatePair_RoundTripsInQueryTextAndParameter()
    {
        using var t = new TestDb();
        const string pair = "a\ud83d\ude00b";
        Assert.Equal(pair, t.Connection.Query("RETURN '" + pair + "' AS s")[0]["s"]);
        Assert.Equal(pair, t.RoundTrip(pair));
    }
}
