package dev.doria.intellij.highlighting

import com.intellij.psi.tree.IElementType
import junit.framework.TestCase
import java.nio.file.Files
import java.nio.file.Path

class DoriaLexerTest : TestCase() {
    fun testConditionalClausesKeepWhereContextualAndComputedHooksHighlighted() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage36a-conditional-capabilities.doria"))
        val tokens = lex(fixture)
        val names = tokens.filter { it.text == "where" }
        assertEquals(8, names.count { it.type == DoriaTokenTypes.KEYWORD })
        assertEquals(1, names.count { it.type == DoriaTokenTypes.FUNCTION_DECLARATION })
        assertEquals(1, names.count { it.type == DoriaTokenTypes.FUNCTION_CALL })
        assertEquals(2, tokens.count { it.text == "get" && it.type == DoriaTokenTypes.KEYWORD })
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
        val multiline = lex("class C<T> { int \$value where /* condition */ (T implements Ready,\n Other)\n { get => 1; } }")
        assertEquals(DoriaTokenTypes.KEYWORD, multiline.first { it.text == "where" }.type)
        assertEquals(DoriaTokenTypes.KEYWORD, multiline.first { it.text == "get" }.type)
        val ordinary = lex("function where(int \$where): int { return \$where; } where(1); \$value->where(); \"where (T implements Ready)\"; // where (T implements Ready)\n")
        assertFalse(ordinary.any { it.text == "where" && it.type == DoriaTokenTypes.KEYWORD })
    }

    fun testConsumingReceiversDoNotChangeCallbackOwnershipOrInvocationTokens() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage36a-consuming-methods.doria"))
        val tokens = lex(fixture)
        for (modifier in listOf("consuming", "take", "writable")) {
            val occurrences = tokens.filter { it.text == modifier }
            assertTrue(modifier, occurrences.isNotEmpty())
            assertTrue(modifier, occurrences.all { it.type == DoriaTokenTypes.MODIFIER })
        }
        assertEquals(2, tokens.count { it.text == "consuming" })
        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "once" }.type)
        for (name in listOf("finish", "continueBuilding", "accept", "acceptOnce", "acceptWriter")) {
            assertEquals(name, DoriaTokenTypes.FUNCTION_DECLARATION, tokens.first { it.text == name }.type)
        }
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testConsumingModifierRespectsTriviaAndIdentifierBoundaries() {
        val tokens = lex(
            "internal consuming /* receiver */\n function finish(): void {} " +
                "consumingValue consuming_more consuming1 \$consuming; \"consuming\"; // consuming\n",
        )
        assertEquals(DoriaTokenTypes.MODIFIER, tokens.first { it.text == "consuming" }.type)
        assertEquals(DoriaTokenTypes.FUNCTION_DECLARATION, tokens.first { it.text == "finish" }.type)
        for (name in listOf("consumingValue", "consuming_more", "consuming1")) {
            assertEquals(name, DoriaTokenTypes.IDENTIFIER, tokens.first { it.text == name }.type)
        }
        assertEquals(DoriaTokenTypes.VARIABLE, tokens.first { it.text == "\$consuming" }.type)
        assertEquals(DoriaTokenTypes.STRING, tokens.first { it.text == "\"consuming\"" }.type)
        assertEquals(DoriaTokenTypes.COMMENT, tokens.first { it.text.startsWith("//") }.type)
    }

    fun testStage36HookHeadsKeepOrdinaryGetAndSetCallableNames() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage36-property-hooks.doria"))
        val tokens = lex(fixture)
        val hookNames = tokens.filter { it.text in setOf("get", "set") }
        assertEquals(13, hookNames.count { it.type == DoriaTokenTypes.KEYWORD })
        assertEquals(4, hookNames.count { it.type == DoriaTokenTypes.FUNCTION_DECLARATION })
        assertEquals(4, hookNames.count { it.type == DoriaTokenTypes.METHOD_CALL })
        assertEquals(3, hookNames.count { it.type == DoriaTokenTypes.FUNCTION_CALL })
        val borrowedNames = tokens.filter { it.text == "borrowed" }
        assertEquals(2, borrowedNames.count { it.type == DoriaTokenTypes.MODIFIER })
        assertEquals(2, borrowedNames.count { it.type == DoriaTokenTypes.FUNCTION_DECLARATION })
        assertEquals(1, borrowedNames.count { it.type == DoriaTokenTypes.FUNCTION_CALL })
        assertEquals(1, borrowedNames.count { it.type == DoriaTokenTypes.METHOD_CALL })
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
        assertEquals(DoriaTokenTypes.MODIFIER, tokens.first { it.text == "take" }.type)
        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "throws" }.type)
    }

    fun testHookDeclarationHeadsAcceptTypedParametersAndTrivia() {
        for (source in listOf(
            "get;", "get => \$this->value;", "writable get {", "get throws Failure => 1;",
            "get /* comment */ => 1;", "set (int \$value);",
            "borrowed get;", "writable borrowed get throws Failure {",
            "set (take List<string> \$value) throws Failure {",
            "set (?Acme\\Value[] \$value) => \$this->value = \$value;",
            "set (Dictionary<string, List<?int>> \$value) {",
            "set (function(int): string \$value) {",
        )) {
            val token = lex("class Example { writable int \$property { $source } }")
                .first { it.text in setOf("get", "set") }
            assertEquals(source, DoriaTokenTypes.KEYWORD, token.type)
        }
    }

    fun testMultilineHookHeadersAndNestedBodiesPreserveScopeOnRestart() {
        val source = "class Example { writable List<string> \$items /* property */\n" +
            "{ writable borrowed /* result */\n get\n throws Failure\n { if (true) { set(value: get()); } return \$this->items; }\n" +
            "set /* setter */ (\n take List<string> \$value\n ) throws Failure\n { \$this->items = \$value; } }\n" +
            "int \$next { get => get(); } function get(): int { return 1; } }"
        val tokens = lex(source)
        assertEquals(3, tokens.count { it.text in setOf("get", "set") && it.type == DoriaTokenTypes.KEYWORD })
        assertEquals(DoriaTokenTypes.MODIFIER, tokens.first { it.text == "borrowed" }.type)
        val lexer = DoriaLexer()
        lexer.start(source)
        while (lexer.tokenType != null) {
            val text = source.substring(lexer.tokenStart, lexer.tokenEnd)
            if (text in setOf("get", "set", "borrowed") &&
                lexer.tokenType in setOf(DoriaTokenTypes.KEYWORD, DoriaTokenTypes.MODIFIER)) {
                val restarted = DoriaLexer()
                restarted.start(source, lexer.tokenStart, source.length, lexer.state)
                assertEquals(lexer.tokenType, restarted.tokenType)
                assertEquals(lexer.tokenEnd, restarted.tokenEnd)
            }
            lexer.advance()
        }
    }

    fun testHookNamesDoNotReserveCallsPropertiesOrIdentifierPrefixes() {
        val source = "get set getter setter forget reset; " +
            "get(); set(1); set(\$value); set(value: get()); set(fn(int \$value) => \$value); " +
            "Accessors::get(); Accessors::set(\$value); " +
            "\$object->get; \$object->set; Accessors::get; " +
            "\"get => set (int \$value)\"; // get => set (int \$value)\n"
        val tokens = lex(source)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.KEYWORD && it.text in setOf("get", "set") })
        assertEquals(2, tokens.count { it.type == DoriaTokenTypes.STATIC_METHOD_CALL })
        assertEquals(2, tokens.count { it.type == DoriaTokenTypes.PROPERTY })
        assertEquals(1, tokens.count { it.type == DoriaTokenTypes.STATIC_PROPERTY })
    }

    fun testBackingInitializersKeepExpressionBodiesSeparateFromHooks() {
        for (initializer in listOf(
            "\"\"", "\"{ get; set(int \$value); }\"",
            "[\"value\" => [get(), 2]]", "Factory::make(get())",
            "fn(): int => get()",
            "function(): int { set(value: get()); return get(); }",
            "match (get()) { true => get(), false => 0 }",
            "when (true): int { set(value: get()); return 1; } else { return 0; }",
            "given { let \$initial = get(); } when (true): int { return \$initial; } else { return 0; }",
            "Factory::make(function(): int { return get(); })",
        )) {
            for (separator in listOf("", "\n/* hooks follow */\n")) {
                val source = "class Example { writable mixed \$value = $initializer$separator{" +
                    "get => \$this->value; set (mixed \$value) { \$this->value = \$value; } } " +
                    "function get(): int { return 1; } }"
                val tokens = lex(source)
                assertEquals(source, listOf("get", "set"), tokens.filter {
                    it.text in setOf("get", "set") && it.type == DoriaTokenTypes.KEYWORD
                }.map { it.text })
                assertTrue(tokens.any { it.text == "get" && it.type == DoriaTokenTypes.FUNCTION_DECLARATION })
            }
            assertFalse(lex("let \$value = $initializer; set(value: get());").any {
                it.text in setOf("get", "set") && it.type == DoriaTokenTypes.KEYWORD
            })
        }
    }

    fun testBorrowedRemainsAnOrdinaryNameOutsideHookHeaders() {
        val tokens = lex("borrowed; borrowedValue; borrowed(); Accessors::borrowed(); " +
            "\$object->borrowed(); \$object->borrowed; Accessors::borrowed; " +
            "function borrowed(): void {} " +
            "class Example { List<string> \$items { get => borrowed(); " +
            "set (take List<string> \$value) { borrowed(); } } " +
            "function borrowed(): void {} } \"borrowed get\"; // borrowed get\n")
        val names = tokens.filter { it.text == "borrowed" }
        assertEquals(3, names.count { it.type == DoriaTokenTypes.FUNCTION_CALL })
        assertEquals(2, names.count { it.type == DoriaTokenTypes.FUNCTION_DECLARATION })
        assertEquals(1, names.count { it.type == DoriaTokenTypes.METHOD_CALL })
        assertEquals(1, names.count { it.type == DoriaTokenTypes.STATIC_METHOD_CALL })
        assertFalse(names.any { it.type in setOf(DoriaTokenTypes.KEYWORD, DoriaTokenTypes.MODIFIER) })
    }

    fun testBorrowGetIsRejectedWithoutChangingBorrowParameters() {
        val tokens = lex("class Example { List<string> \$items { borrow /* wrong spelling */\n get; } " +
            "function __construct(borrow List<string> \$source) {} }")
        val modifiers = tokens.filter { it.text == "borrow" }
        assertEquals(listOf(DoriaTokenTypes.INVALID, DoriaTokenTypes.MODIFIER), modifiers.map { it.type })
    }

    fun testStage35RetainedSourceModifierAndCurrentMethod() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage35-core-iteration.doria"))
        val tokens = lex(fixture)
        val modifiers = tokens.filter { it.text == "borrow" }
        assertEquals(2, modifiers.size)
        for (token in modifiers) assertEquals(DoriaTokenTypes.MODIFIER, token.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testStage35InterfaceRuntimeFixtureKeepsExistingTokens() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage35-interface-runtime.doria"))
        val tokens = lex(fixture)
        for (name in listOf("SharedReference", "WeakReference", "WritableSharedReference", "WritableWeakReference", "ReadonlySharedReferenceAccess", "WritableSharedReferenceAccess")) {
            val token = tokens.first { it.text == name }
            assertEquals(DoriaTokenTypes.COLLECTION_TYPE, token.type)
        }
        for (token in tokens.filter { it.text in setOf("interface", "extends", "implements") }) {
            assertEquals(DoriaTokenTypes.KEYWORD, token.type)
        }
        for (token in tokens.filter { it.text in setOf("shared", "writable") }) {
            assertEquals(DoriaTokenTypes.MODIFIER, token.type)
        }
        assertEquals(DoriaTokenTypes.TYPE_TEST_OPERATOR, tokens.first { it.text == "is" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testStage35ContractFixtureKeepsGraphSemanticsInCompiler() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage35-contracts.doria"))
        val tokens = lex(fixture)
        for (token in tokens.filter { it.text == "uses" }) {
            assertEquals(DoriaTokenTypes.TRAIT_USES_KEYWORD, token.type)
        }
        for (token in tokens.filter { it.text in setOf("interface", "trait", "extends", "implements", "as", "insteadof") }) {
            assertEquals(DoriaTokenTypes.KEYWORD, token.type)
        }
        for (token in tokens.filter { it.text in setOf("internal", "writable", "static") }) {
            assertEquals(DoriaTokenTypes.MODIFIER, token.type)
        }
        assertEquals(DoriaTokenTypes.METHOD_CALL, tokens.last { it.text == "renderAlternative" }.type)
        assertEquals(DoriaTokenTypes.STATIC_METHOD_CALL, tokens.last { it.text == "typeLabel" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testIndexedForeachFixturesKeepRolesInCompilerSemantics() {
        val accepted = Files.readString(
            Path.of("..", "..", "fixtures", "indexed-foreach.doria"),
        )
        val rejected = Files.readString(
            Path.of("..", "..", "fixtures", "indexed-foreach-rejected.doria"),
        )

        val acceptedTokens = lex(accepted)
        for (binding in listOf("\$line", "\$content", "\$index", "\$name", "\$count")) {
            for (token in acceptedTokens.filter { it.text == binding }) {
                assertEquals(DoriaTokenTypes.VARIABLE, token.type)
            }
        }
        assertFalse(acceptedTokens.any { it.type == DoriaTokenTypes.INVALID })
        assertFalse(lex(rejected).any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testStage34InheritancePresentationUsesAcceptedKeywordAndTypeTokens() {
        val tokens = lex(
            "open class Base { open function value(): int { return 1; } } " +
                "class Child extends Base { override function value(): int { return parent::value(); } }",
        )

        for (word in listOf("open", "override", "extends", "parent")) {
            for (token in tokens.filter { it.text == word }) {
                assertEquals(DoriaTokenTypes.KEYWORD, token.type)
            }
        }
        for (token in tokens.filter { it.text == "Base" || it.text == "Child" }) {
            assertEquals(DoriaTokenTypes.TYPE_NAME, token.type)
        }
        assertEquals(DoriaTokenTypes.STATIC_METHOD_CALL, tokens.last { it.text == "value" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testConstructorParameterRolesUseAcceptedKeywordTokens() {
        val tokens = lex(
            "class Value { function __construct(parameter string \$raw) {} } " +
                "open class Base { function __construct(string \$title) {} } " +
                "class Child extends Base { function __construct(override string \$title) {} } " +
                "param parameterized; \"parameter override\"; // parameter override\n",
        )

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "parameter" }.type)
        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "override" }.type)
        assertEquals(DoriaTokenTypes.IDENTIFIER, tokens.first { it.text == "param" }.type)
        assertEquals(DoriaTokenTypes.IDENTIFIER, tokens.first { it.text == "parameterized" }.type)
        assertEquals(DoriaTokenTypes.STRING, tokens.first { it.text == "\"parameter override\"" }.type)
        assertEquals(DoriaTokenTypes.COMMENT, tokens.first { it.text.startsWith("//") }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testReservedMemberNamesUseOrdinaryMemberTokens() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "stage36a-reserved-members.doria"))
        val tokens = lex(fixture + "\nasync await spawn scope")
        for (name in listOf("async", "await", "spawn", "scope")) {
            val names = tokens.filter { it.text == name }
            assertEquals(DoriaTokenTypes.FUNCTION_DECLARATION, names.first().type)
            assertEquals(
                if (name in listOf("spawn", "scope")) DoriaTokenTypes.STATIC_METHOD_CALL else DoriaTokenTypes.METHOD_CALL,
                names[names.lastIndex - 1].type,
            )
            assertEquals(DoriaTokenTypes.KEYWORD, names.last().type)
        }
    }

    fun testForeignFunctionsUseKeywordTypeAndMemberTokens() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "foreign-functions.doria"))
        val tokens = lex(fixture)
        for (keyword in listOf("declare", "unsafe", "extern", "struct", "union")) {
            val occurrences = tokens.filter { it.text == keyword }
            assertTrue(keyword, occurrences.isNotEmpty())
            assertTrue(keyword, occurrences.all { it.type == DoriaTokenTypes.KEYWORD })
        }
        for (name in listOf("cast", "borrow", "reclaim", "create")) {
            assertEquals(name, DoriaTokenTypes.STATIC_METHOD_CALL, tokens.first { it.text == name }.type)
        }
        assertEquals(DoriaTokenTypes.COLLECTION_TYPE, tokens.first { it.text == "ArrayRegion" }.type)
        assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.last { it.text == "Pointer" }.type)
        assertEquals(DoriaTokenTypes.CLASS_CONSTANT, tokens.first { it.text == "SIZE" }.type)
        assertEquals(DoriaTokenTypes.DOC_COMMENT_TAG, tokens.first { it.text == "@safety" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
        val names = lex("\$value->struct; function union(): void {} \$gate->not(\$other); Window::open(); new Box<int>(1); \$items->map<string>(fn (int \$item) => \"\");")
        assertEquals(DoriaTokenTypes.PROPERTY, names.first { it.text == "struct" }.type)
        assertEquals(DoriaTokenTypes.FUNCTION_DECLARATION, names.first { it.text == "union" }.type)
        assertEquals(DoriaTokenTypes.METHOD_CALL, names.first { it.text == "not" }.type)
        assertEquals(DoriaTokenTypes.STATIC_METHOD_CALL, names.first { it.text == "open" }.type)
        assertEquals(DoriaTokenTypes.TYPE_NAME, names.first { it.text == "Box" }.type)
        assertEquals(DoriaTokenTypes.METHOD_CALL, names.first { it.text == "map" }.type)
    }

    fun testNativeTestingSlice2UsesOrdinaryCallMemberAndTypeTokens() {
        val fixture = Files.readString(
            Path.of("..", "..", "fixtures", "native-testing-slice2.doria"),
        )
        val tokens = lex(fixture)

        assertEquals(DoriaTokenTypes.FUNCTION_CALL, tokens.last { it.text == "expect" }.type)
        assertEquals(DoriaTokenTypes.FUNCTION_CALL, tokens.last { it.text == "fail" }.type)
        for (token in tokens.filter { it.text == "toEqual" || it.text == "toBeGreaterThan" }) {
            assertEquals(DoriaTokenTypes.METHOD_CALL, token.type)
        }
        assertEquals(DoriaTokenTypes.PROPERTY, tokens.first { it.text == "not" }.type)
        assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.last { it.text == "AssertionError" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testNativeTestingSlice3KeepsMatcherSemanticsInTheLanguageServer() {
        val fixture = Files.readString(
            Path.of("..", "..", "fixtures", "native-testing-slice3.doria"),
        )
        val tokens = lex(fixture)

        for (name in listOf("toHaveCount", "toContain", "toHaveKey", "toHaveValue", "toThrow")) {
            for (token in tokens.filter { it.text == name }) {
                assertEquals(DoriaTokenTypes.METHOD_CALL, token.type)
            }
        }
        assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.last { it.text == "Failure" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testTopLevelInternalDeclarationsKeepModifierAndDeclarationHighlighting() {
        val tokens = lex(
            "internal class Helper {} " +
                "internal enum State { case Ready; } " +
                "internal interface Contract {} " +
                "internal trait Support {} " +
                "internal function helper(): void {} " +
                "internal const int LIMIT = 10;",
        )

        for (token in tokens.filter { it.text == "internal" }) {
            assertEquals(DoriaTokenTypes.MODIFIER, token.type)
        }
        for (name in listOf("Helper", "Contract", "Support")) {
            assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.first { it.text == name }.type)
        }
        assertEquals(DoriaTokenTypes.ENUM_DECLARATION, tokens.first { it.text == "State" }.type)
        assertEquals(DoriaTokenTypes.FUNCTION_DECLARATION, tokens.first { it.text == "helper" }.type)
        assertEquals(DoriaTokenTypes.CLASS_CONSTANT, tokens.first { it.text == "LIMIT" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testNestedAttributeBracketsDoNotCloseTheAttributeEarly() {
        val tokens = lex("#[Module(imports: [Factory::make(values: [])])] class App {}")

        assertEquals(DoriaTokenTypes.ATTRIBUTE_DELIMITER, tokens.first().type)
        assertEquals("#[", tokens.first().text)
        assertEquals(DoriaTokenTypes.ATTRIBUTE_DELIMITER, tokens.last { it.text == "]" }.type)
        assertEquals(4, tokens.count { it.type == DoriaTokenTypes.BRACKET })
        assertEquals(DoriaTokenTypes.ATTRIBUTE_ARGUMENT, tokens.first { it.text == "imports" }.type)
        assertEquals(DoriaTokenTypes.ATTRIBUTE_ARGUMENT, tokens.first { it.text == "values" }.type)
        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "class" }.type)
    }

    fun testStage32AttributePresentationPreservesHashCommentsAndMalformedBoundaries() {
        val tokens = lex(
            "#[Attribute] #[Acme\\Metadata\\Route(path: \"/\")] " +
                "# comment\n# [Test]\n#[] function invalid(): void {}",
        )

        for (name in listOf("Attribute", "Acme", "Metadata", "Route")) {
            assertEquals(DoriaTokenTypes.ATTRIBUTE_NAME, tokens.first { it.text == name }.type)
        }
        assertEquals(DoriaTokenTypes.ATTRIBUTE_ARGUMENT, tokens.first { it.text == "path" }.type)
        assertEquals(2, tokens.count { it.type == DoriaTokenTypes.COMMENT })
        assertFalse(
            tokens.any { it.text.isNotEmpty() && it.type == DoriaTokenTypes.ATTRIBUTE_NAME && it.text == "]" },
        )
        assertFalse(tokens.any { it.type.toString().contains("PARSER") })
    }

    fun testStage22TypeTestAndRejectedPhpOperator() {
        val tokens = lex("if (\$payload is string) { echo \$payload instanceof User; }")

        assertEquals(DoriaTokenTypes.TYPE_TEST_OPERATOR, tokens.first { it.text == "is" }.type)
        assertEquals(DoriaTokenTypes.INVALID, tokens.first { it.text == "instanceof" }.type)
    }

    fun testFloatExponentsAreOneNumberAndIncompleteExponentsAreInvalid() {
        val fixture = Files.readString(Path.of("..", "..", "fixtures", "float-exponents.doria"))
        val tokens = lex(fixture)
        for (literal in listOf("1e20", "1E20", "1.5e-3", "1.5e+3", "6.02214076e23", "1.1920929e-7")) {
            assertEquals(literal, DoriaTokenTypes.NUMBER, tokens.first { it.text == literal }.type)
        }
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })

        for ((source, literal) in listOf("1e;" to "1e", "1E+;" to "1E+", "1.5e- 3;" to "1.5e-")) {
            assertEquals(source, DoriaTokenTypes.INVALID, lex(source).first { it.text == literal }.type)
        }
    }

    fun testNeverIsNotAdvertisedAsAPrimitiveType() {
        val tokens = lex("never \$result = fail();")

        assertEquals(DoriaTokenTypes.IDENTIFIER, tokens.first { it.text == "never" }.type)
    }

    fun testSequenceFillSeparatorRemainsValidPunctuation() {
        val tokens = lex("let \$flags = [true; \$count];")

        assertEquals(DoriaTokenTypes.BRACKET, tokens.first { it.text == "[" }.type)
        assertEquals(DoriaTokenTypes.PUNCTUATION, tokens.first { it.text == ";" }.type)
        assertEquals(DoriaTokenTypes.BRACKET, tokens.first { it.text == "]" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testGenericFunctionNameRemainsADeclaration() {
        val tokens = lex("function first<T>(List<T> \$items): ?T { return \$items->first; }")

        assertEquals(
            DoriaTokenTypes.FUNCTION_DECLARATION,
            tokens.first { it.text == "first" }.type,
        )
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testGenericClassDeclarationsAndInstantiationsRemainValidTokens() {
        val tokens = lex(
            "class Box<T implements Displayable> {} " +
                "function use(Box<int> \$box): void {}",
        )

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "class" }.type)
        assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.first { it.text == "Box" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testSharedOwnershipTypesAndReferencedValueUseTypeAndPropertyTokens() {
        val tokens = lex(
            "SharedReference<User> \$user; " +
                "WritableSharedReferenceAccess<User> \$access; " +
                "echo \$user->referencedValue->name;",
        )

        assertEquals(
            DoriaTokenTypes.COLLECTION_TYPE,
            tokens.first { it.text == "SharedReference" }.type,
        )
        assertEquals(
            DoriaTokenTypes.COLLECTION_TYPE,
            tokens.first { it.text == "WritableSharedReferenceAccess" }.type,
        )
        assertEquals(
            DoriaTokenTypes.PROPERTY,
            tokens.first { it.text == "referencedValue" }.type,
        )
    }

    fun testCompleteCollectionFamilyUsesCollectionTypeHighlighting() {
        val tokens = lex(
            "SortedDictionary<int, string> SortedSet<int> PriorityQueue<int> Deque<string> " +
                "ArrayRegion<int> WritableArrayRegion<int>",
        )

        val names = listOf(
            "SortedDictionary", "SortedSet", "PriorityQueue", "Deque", "ArrayRegion", "WritableArrayRegion",
        )
        for (name in names) {
            assertEquals(DoriaTokenTypes.COLLECTION_TYPE, tokens.first { it.text == name }.type)
        }
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testEnumDeclarationsCasesAndMatchKeywordsUseAcceptedTokenKinds() {
        val tokens = lex(
            "enum Status { case Draft; case Ready(int \$code); } " +
                "Status \$status = Status::Draft; " +
                "Status \$ready = Status::Ready(code: 42); " +
                "let \$label = match (take \$ready) { " +
                "Status::Ready(\$value) if \$value > 0 => \$value, " +
                "Status::Ready(\$value) => 0, Status::Draft => 1, default => 0, };",
        )

        assertEquals(DoriaTokenTypes.ENUM_DECLARATION, tokens.first { it.text == "Status" }.type)
        for (token in tokens.filter { it.text == "Draft" }) {
            assertEquals(DoriaTokenTypes.ENUM_CASE, token.type)
        }
        for (token in tokens.filter { it.text == "Ready" }) {
            assertEquals(DoriaTokenTypes.ENUM_CASE, token.type)
        }
        for (keyword in listOf("enum", "case", "match", "if", "default")) {
            assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == keyword }.type)
        }
        assertEquals(DoriaTokenTypes.MODIFIER, tokens.first { it.text == "take" }.type)
        for (binding in tokens.filter { it.text == "\$value" }) {
            assertEquals(DoriaTokenTypes.VARIABLE, binding.type)
        }
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testMatchGuardsDoNotCreateWhenOrWhereAliases() {
        val tokens = lex("match (\$value) { Item \$item if true => \$item, }")
        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "if" }.type)
        assertFalse(tokens.any { it.text == "where" })
        assertFalse(tokens.any { it.text == "when" })
    }

    fun testEveryAcceptedStage28aFinalizerAttachmentUsesKeywordHighlighting() {
        val tokens = lex(
            "if (true) {} finally {} " +
                "given { true; } if (true) {} finally {} " +
                "let \$a = when (true): int { return 1; } else { return 0; } finally {}; " +
                "let \$b = given { true; } when (true): int { return 1; } else { return 0; } finally {}; " +
                "while (true) {} finally {} " +
                "given { true; } while (true) {} finally {} " +
                "do {} while (false) finally {}",
        )

        for (keyword in listOf("given", "if", "when", "return", "else", "do", "while", "finally")) {
            for (token in tokens.filter { it.text == keyword }) {
                assertEquals(DoriaTokenTypes.KEYWORD, token.type)
            }
        }
        assertFalse(tokens.any { it.text == "elseif" })
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testCheckedErrorSyntaxUsesExecutableKeywordAndTypeHighlighting() {
        val tokens = lex(
            "class Failure implements Error {} " +
                "function fail(): void throws Failure { throw new Failure(); } " +
                "function handle(): void { try { fail(); } catch (Failure \$error) {} finally {} }",
        )

        for (keyword in listOf("try", "catch", "throw", "throws", "finally")) {
            assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == keyword }.type)
        }
        assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.first { it.text == "Error" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testAcceptedClosureGrammarUsesAlignedKeywordModifierAndVariableTokens() {
        val tokens = lex(
            "let \$minimum = 70; " +
                "let writable \$count = 0; " +
                "let \$arrow = fn(int \$value) with (\$minimum) => \$value; " +
                "let \$block = function (int \$value): bool with (writable \$count, take \$message) { return true; }; " +
                "function transform(function(int): string \$mapper): function(string): int {}",
        )

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "fn" }.type)
        for (token in tokens.filter { it.text == "with" }) {
            assertEquals(DoriaTokenTypes.KEYWORD, token.type)
        }
        for (modifier in listOf("writable", "take")) {
            for (token in tokens.filter { it.text == modifier }) {
                assertEquals(DoriaTokenTypes.MODIFIER, token.type)
            }
        }
        for (capture in listOf("\$minimum", "\$count", "\$message")) {
            assertEquals(DoriaTokenTypes.VARIABLE, tokens.last { it.text == capture }.type)
        }
        for (token in tokens.filter { it.text == "function" }) {
            assertEquals(DoriaTokenTypes.KEYWORD, token.type)
        }
        assertEquals(
            DoriaTokenTypes.FUNCTION_DECLARATION,
            tokens.first { it.text == "transform" }.type,
        )
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testStage30aFunctionTypesAndCallableCallsUseAlignedPresentationTokens() {
        val tokens = lex(
            "function writable(writable Counter): void \$writer; " +
                "function once(take Payload): string \$consumer; " +
                "function((function(): int throws ParseError), string): void \$nested; " +
                "\$consumer(1); transform(2); \$service->transform(3);",
        )

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "once" }.type)
        for (token in tokens.filter { it.text == "throws" }) {
            assertEquals(DoriaTokenTypes.KEYWORD, token.type)
        }
        for (token in tokens.filter { it.text == "writable" || it.text == "take" }) {
            assertEquals(DoriaTokenTypes.MODIFIER, token.type)
        }
        assertEquals(DoriaTokenTypes.VARIABLE, tokens.first { it.text == "\$consumer" }.type)
        assertEquals(DoriaTokenTypes.FUNCTION_CALL, tokens.first { it.text == "transform" }.type)
        assertEquals(DoriaTokenTypes.METHOD_CALL, tokens.last { it.text == "transform" }.type)
        assertFalse(tokens.any { it.type == DoriaTokenTypes.INVALID })
    }

    fun testOnceAndRejectedTakeInvocationRespectLexicalContext() {
        val tokens = lex(
            "function once(): Payload; function take(): Payload; " +
                "function(take Payload): void \$consumer; " +
                "onceOnly once_more once1 \$once; \"once\"; // once\n",
        )

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "once" }.type)
        assertEquals(DoriaTokenTypes.INVALID, tokens.first { it.text == "take" }.type)
        assertEquals(DoriaTokenTypes.MODIFIER, tokens.last { it.text == "take" }.type)
        for (identifier in listOf("onceOnly", "once_more", "once1")) {
            assertEquals(DoriaTokenTypes.IDENTIFIER, tokens.first { it.text == identifier }.type)
        }
        assertEquals(DoriaTokenTypes.VARIABLE, tokens.first { it.text == "\$once" }.type)
        assertEquals(DoriaTokenTypes.STRING, tokens.first { it.text == "\"once\"" }.type)
        assertEquals(DoriaTokenTypes.COMMENT, tokens.first { it.text.startsWith("//") }.type)

        for (source in listOf(
            "function /* comment */ take(): Payload;",
            "function // comment\n take(): Payload;",
            "function # comment\n take /* comment */ (): Payload;",
        )) {
            assertEquals(
                source,
                DoriaTokenTypes.INVALID,
                lex(source).first { it.text == "take" }.type,
            )
        }
        assertFalse(
            lex("// function\n take(): Payload;")
                .any { it.text == "take" && it.type == DoriaTokenTypes.INVALID },
        )
    }

    fun testClosureKeywordsRespectIdentifierStringAndCommentBoundaries() {
        val tokens = lex("fnord withdraw functionality; \"fn with\"; // fn with\n")

        for (identifier in listOf("fnord", "withdraw", "functionality")) {
            assertEquals(DoriaTokenTypes.IDENTIFIER, tokens.first { it.text == identifier }.type)
        }
        assertEquals(DoriaTokenTypes.STRING, tokens.first { it.text == "\"fn with\"" }.type)
        assertEquals(DoriaTokenTypes.COMMENT, tokens.first { it.text.startsWith("//") }.type)
        assertFalse(tokens.any { it.text == "fn" || it.text == "with" })
    }

    fun testCompilerOwnsMalformedCaptureDiagnosticsWithoutCommentFalsePositives() {
        for (source in listOf(
            "let \$f = fn(int \$value) with () => \$value;",
            "let \$f = fn(int \$value) with (&\$outside) => \$value;",
            "let \$f = fn(int \$value) with (writable &\$outside) => \$value;",
            "let \$f = fn(int \$value) with (readonly \$outside) => \$value;",
            "let \$f = fn(int \$value) with (\$outside /* readonly & */) => \$value;",
        )) {
            val tokens = lex(source)
            assertFalse(source, tokens.any { it.type == DoriaTokenTypes.INVALID })
        }

        val commentTokens = lex(
            "let \$f = fn(int \$value) with (\$outside /* readonly & */) => \$value;",
        )
        assertEquals(
            DoriaTokenTypes.COMMENT,
            commentTokens.first { it.text.startsWith("/*") }.type,
        )

        val legacyUse = lex("let \$f = fn(int \$value) use (\$outside) => \$value;")
        assertEquals(DoriaTokenTypes.INVALID, legacyUse.first { it.text == "use" }.type)
    }

    fun testDoriaParameterModifiersRemainDistinctInsideDocumentationComments() {
        val tokens = lex(
            "/**\n" +
                " * @param internal writable List<string> \$items Items to render.\n" +
                " * @param take Payload \$payload Payload to consume.\n" +
                " */",
        )

        for (modifier in listOf("internal", "writable", "take")) {
            assertEquals(DoriaTokenTypes.MODIFIER, tokens.first { it.text == modifier }.type)
        }
        assertEquals(DoriaTokenTypes.COLLECTION_TYPE, tokens.first { it.text == "List" }.type)
        assertEquals(DoriaTokenTypes.PRIMITIVE_TYPE, tokens.first { it.text == "string" }.type)
        assertEquals(DoriaTokenTypes.TYPE_NAME, tokens.first { it.text == "Payload" }.type)
        assertEquals(DoriaTokenTypes.VARIABLE, tokens.first { it.text == "\$items" }.type)
    }

    fun testNamespaceIndividualAliasAndGroupedImportsUsePresentationTokens() {
        val tokens = lex(
            "namespace Acme\\Editor;\n" +
                "use Acme\\Model\\User;\n" +
                "use Acme\\Http\\Client as HttpClient;\n" +
                "use Doria\\Std\\Math\\{\n" +
                "Vector2,\n" +
                "Vector3 as Position3,\n" +
                "};\n" +
                "include \"generated/routes.doria\";",
        )

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "namespace" }.type)
        for (segment in listOf("Acme", "Editor")) {
            assertEquals(
                DoriaTokenTypes.NAMESPACE_PATH,
                tokens.first { it.text == segment }.type,
            )
        }
        assertEquals(3, tokens.count { it.type == DoriaTokenTypes.IMPORT_USE_KEYWORD })
        for (alias in listOf("HttpClient", "Position3")) {
            assertEquals(DoriaTokenTypes.IMPORT_ALIAS, tokens.first { it.text == alias }.type)
        }
        for (entry in listOf("Vector2", "Vector3")) {
            assertEquals(DoriaTokenTypes.IMPORT_PATH, tokens.first { it.text == entry }.type)
        }
        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "include" }.type)
        assertEquals(
            DoriaTokenTypes.STRING,
            tokens.first { it.text == "\"generated/routes.doria\"" }.type,
        )
    }

    fun testSingleSegmentNamespaceUsesNamespacePresentationTokens() {
        val tokens = lex("namespace First;")

        assertEquals(DoriaTokenTypes.KEYWORD, tokens.first { it.text == "namespace" }.type)
        assertEquals(DoriaTokenTypes.NAMESPACE_PATH, tokens.first { it.text == "First" }.type)
    }

    fun testRejectedNamespaceDirectiveShapesAreNotPresentedAsImports() {
        for (source in listOf(
            "use \\Acme\\Http\\Client;",
            "use Acme\\*;",
            "use Acme\\{};",
            "use function Acme\\makeValue;",
            "use const Acme\\LIMIT;",
            "function nested(): void {\n    use Acme\\Model\\User;\n}",
        )) {
            assertFalse(source, lex(source).any { it.type == DoriaTokenTypes.IMPORT_USE_KEYWORD })
        }
    }

    private fun lex(source: String): List<Token> {
        val lexer = DoriaLexer()
        lexer.start(source)
        return buildList {
            while (lexer.tokenType != null) {
                add(Token(lexer.tokenType!!, source.substring(lexer.tokenStart, lexer.tokenEnd)))
                lexer.advance()
            }
        }
    }

    private data class Token(val type: IElementType, val text: String)
}
