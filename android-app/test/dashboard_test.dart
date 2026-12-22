import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:slopd_control/control.dart';
import 'package:slopd_control/dashboard.dart';
import 'package:slopd_control/ui.dart';

void main() {
  Future<_DashboardApi> dashboard(
    WidgetTester tester,
    List<List<String>> tags,
  ) async {
    final fake = _DashboardApi(tags);
    final api = ControlConnection(fake, () async => fake);
    addTearDown(() async {
      await tester.pumpWidget(const SizedBox.shrink());
      await api.close();
      api.dispose();
    });
    await tester.pumpWidget(
      MaterialApp(
        theme: appTheme(Brightness.light),
        home: Dashboard(api: api, name: 'Test', connection: 'SSH'),
      ),
    );
    await tester.pumpAndSettle();
    return fake;
  }

  final tagFilter = find.byWidgetPredicate(
    (widget) =>
        widget is DropdownButton<String> &&
        widget.items!.any(
          (item) =>
              item.child is Text && (item.child as Text).data == 'All tags',
        ),
  );

  testWidgets('a pending launch leaves Start agent available', (tester) async {
    final fake = await dashboard(tester, [[]]);
    final first = Completer<CommandResult>();
    fake.pendingStart = first;

    Future<void> start() async {
      await tester.tap(
        find.widgetWithText(FloatingActionButton, 'Start agent'),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, 'Start'));
      await tester.pumpAndSettle();
    }

    await start();
    fake.pendingStart = null;
    await start();
    expect(fake.commands.where((args) => args.first == 'run'), hasLength(2));
    expect(find.text('Ready %2'), findsOneWidget);
    first.complete(CommandResult('%1', '', 0));
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
  });

  testWidgets('literal all tag can be selected and cleared', (tester) async {
    await dashboard(tester, [
      ['all'],
      ['worker'],
    ]);
    expect(tester.takeException(), isNull);
    expect(find.text('Agents · 2/2'), findsOneWidget);
    await tester.tap(find.byTooltip('Filters and sort'));
    await tester.pumpAndSettle();
    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    await tester.tap(find.text('all').last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 1/2'), findsOneWidget);
    expect(find.text('Agent 0'), findsOneWidget);
    expect(find.text('Agent 1'), findsNothing);

    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    await tester.tap(find.text('All tags').last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 2/2'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('removed tag resets filter in the same refresh', (tester) async {
    final fake = await dashboard(tester, [
      ['worker'],
      [],
    ]);
    await tester.tap(find.byTooltip('Filters and sort'));
    await tester.pumpAndSettle();
    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    await tester.tap(find.text('worker').last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 1/2'), findsOneWidget);

    fake.tags[0] = [];
    await tester.tap(find.byTooltip('Refresh'));
    await tester.pumpAndSettle();
    expect(find.text('Agents · 2/2'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('long tag fits narrow dashboard and remains selectable', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(360, 720));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    final tag = 'a' * 100;
    await dashboard(tester, [
      [tag],
      [],
    ]);
    expect(tester.takeException(), isNull);
    await tester.tap(find.byTooltip('Filters and sort'));
    await tester.pumpAndSettle();
    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    await tester.tap(find.text(tag).last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 1/2'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  for (final size in [
    const Size(360, 720),
    const Size(411, 914),
    const Size(914, 411),
  ]) {
    testWidgets('dashboard prioritizes a lazy agent list at $size', (
      tester,
    ) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = size;
      addTearDown(tester.view.resetDevicePixelRatio);
      addTearDown(tester.view.resetPhysicalSize);
      await dashboard(
        tester,
        List.generate(1000, (_) => ['worker', 'all', 'another']),
      );
      if (size.width > size.height) {
        await tester.tap(find.widgetWithText(TextField, 'Search agents'));
        tester.view.viewInsets = const FakeViewPadding(bottom: 261);
        addTearDown(tester.view.resetViewInsets);
        await tester.pumpAndSettle();
      }
      final bottom = size.height - (size.width > size.height ? 261 : 0);
      final visible = find
          .textContaining(RegExp(r'^Agent [0-9]+$'))
          .evaluate()
          .where((element) {
            final box = element.renderObject! as RenderBox;
            final top = box.localToGlobal(Offset.zero).dy;
            return top >= 0 && top + box.size.height <= bottom;
          })
          .length;
      expect(
        visible,
        greaterThanOrEqualTo(
          size.width > size.height
              ? 1
              : size.height > 800
              ? 6
              : 4,
        ),
      );
      expect(tester.getTopLeft(find.text('Agent 0')).dy, lessThan(200));
      expect(find.byKey(const ValueKey('agent-%999')), findsNothing);
      expect(find.textContaining('Uptime'), findsNothing);
      expect(tester.takeException(), isNull);
    });
  }

  testWidgets(
    'agent list renders before diagnostics and survives partial errors',
    (tester) async {
      final fake = _DashboardApi([
        ['worker'],
      ]);
      fake.diagnostics = Completer<CommandResult>();
      final api = ControlConnection(fake, () async => fake);
      await tester.pumpWidget(
        MaterialApp(
          theme: appTheme(Brightness.light),
          home: Dashboard(api: api, name: 'Test', connection: 'SSH'),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('Agent 0'), findsOneWidget);
      expect(find.byType(CircularProgressIndicator), findsNothing);
      fake.diagnostics!.completeError(StateError('diagnostics unavailable'));
      await tester.pumpAndSettle();
      expect(find.text('Agent 0'), findsOneWidget);
      expect(api.disconnected, isFalse);
      await tester.tap(find.byTooltip('Server details'));
      await tester.pumpAndSettle();
      expect(find.textContaining('Server status unavailable'), findsOneWidget);
      await tester.pumpWidget(const SizedBox.shrink());
      await api.close();
      api.dispose();
    },
  );

  testWidgets('restore remains usable with landscape keyboard', (tester) async {
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetDevicePixelRatio);
    tester.view.physicalSize = const Size(760, 360);
    addTearDown(tester.view.resetPhysicalSize);
    final fake = await dashboard(tester, []);
    await tester.tap(find.byType(PopupMenuButton<String>).first);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Restore checkpoint'));
    await tester.pumpAndSettle();
    final field = find.widgetWithText(
      TextField,
      'Additional tags (one per line)',
    );
    await tester.enterText(field, 'worker\nall\nworker');
    tester.view.viewInsets = const FakeViewPadding(bottom: 180);
    addTearDown(tester.view.resetViewInsets);
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    await tester.tap(find.widgetWithText(FilledButton, 'Restore'));
    await tester.pumpAndSettle();
    expect(
      fake.commands,
      contains(equals(['restore', '--tag', 'worker', '--tag', 'all'])),
    );
    expect(tester.takeException(), isNull);
  });

  testWidgets(
    'restore keeps focused input visible above a tall landscape IME',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetDevicePixelRatio);
      tester.view.physicalSize = const Size(914, 411);
      addTearDown(tester.view.resetPhysicalSize);
      tester.view.padding = const FakeViewPadding(top: 28);
      addTearDown(tester.view.resetPadding);
      final fake = await dashboard(tester, []);
      await tester.tap(find.byType(PopupMenuButton<String>).first);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Restore checkpoint'));
      await tester.pumpAndSettle();
      final field = find.widgetWithText(
        TextField,
        'Additional tags (one per line)',
      );
      await tester.enterText(field, 'worker');
      tester.view.viewInsets = const FakeViewPadding(bottom: 261);
      addTearDown(tester.view.resetViewInsets);
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull);
      expect(field.hitTestable(), findsOneWidget);
      expect(find.text('Restore checkpoint?').hitTestable(), findsOneWidget);
      final input = find.descendant(
        of: field,
        matching: find.byType(EditableText),
      );
      expect(tester.getRect(input).bottom, lessThanOrEqualTo(150));
      expect(tester.getRect(input).top, greaterThanOrEqualTo(28));
      expect(tester.widget<EditableText>(input).focusNode.hasFocus, isTrue);
      await tester.enterText(field, 'worker\nall');
      await tester.pumpAndSettle();
      final editable = tester.state<EditableTextState>(input).renderEditable;
      final caret = editable.localToGlobal(
        editable.getLocalRectForCaret(const TextPosition(offset: 10)).center,
      );
      expect(caret.dy, lessThan(150));
      expect(caret.dy, greaterThan(28));
      expect(input.hitTestable(), findsOneWidget);
      final restore = find.widgetWithText(FilledButton, 'Restore');
      expect(restore.hitTestable(), findsOneWidget);
      expect(
        find.widgetWithText(TextButton, 'Cancel').hitTestable(),
        findsOneWidget,
      );
      await tester.tap(restore);
      await tester.pumpAndSettle();
      expect(
        fake.commands,
        contains(equals(['restore', '--tag', 'worker', '--tag', 'all'])),
      );
      expect(tester.takeException(), isNull);
    },
  );
}

class _DashboardApi implements ControlApi {
  _DashboardApi(this.tags);

  final List<List<String>> tags;
  final commands = <List<String>>[];
  Completer<CommandResult>? diagnostics, pendingStart;

  @override
  Future<CommandResult> command(
    List<String> arguments, {
    Duration timeout = const Duration(seconds: 45),
  }) async {
    commands.add(arguments);
    if (arguments.first == 'run') {
      return pendingStart != null
          ? pendingStart!.future
          : CommandResult('%2', '', 0);
    }
    if (diagnostics != null && ['status', 'info'].contains(arguments.first)) {
      return diagnostics!.future;
    }
    final Object result = switch (arguments.first) {
      'ps' => [
        for (var i = 0; i < tags.length; i++)
          {
            'pane_id': '%$i',
            'pane_title': 'Agent $i',
            'last_active': 1000 - i,
            'state': 'ready',
            'tags': tags[i],
          },
      ],
      'status' => {'uptime_secs': 10, 'config_generation': 1},
      'info' => {'version': 'test', 'capabilities': <String>[]},
      _ => {},
    };
    return CommandResult(jsonEncode(result), '', 0);
  }

  @override
  Future<CommandStream> openStream(List<String> arguments) =>
      throw UnimplementedError();

  @override
  Future<void> close() async {}
}
